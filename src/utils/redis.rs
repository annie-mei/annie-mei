use r2d2::{ManageConnection, NopErrorHandler, Pool};
use redis::{Cmd, Connection, ConnectionLike, ErrorKind, FromRedisValue, RedisError, RedisResult};
use std::{env, sync::LazyLock, time::Duration};
use tracing::{info, instrument};

use crate::{
    commands::latency::{CacheEntry, SongStage, song_cache_entry, song_io_finish, song_io_start},
    utils::{statics::REDIS_URL, tls::install_rustls_crypto_provider},
};

const CACHE_TTL_SECONDS: u64 = 18_000;
const REDIS_TIMEOUT: Duration = Duration::from_secs(2);
const REDIS_POOL_SIZE: u32 = 8;

#[derive(Clone)]
struct RedisConnectionManager {
    client: redis::Client,
}

struct PooledRedisConnection {
    connection: Connection,
    poisoned: bool,
}

impl PooledRedisConnection {
    #[instrument(name = "redis.query", skip_all)]
    fn query<T: FromRedisValue>(&mut self, command: &Cmd) -> RedisResult<T> {
        let result = command.query(&mut self.connection);
        if result.as_ref().is_err_and(|error| error.is_io_error()) {
            self.poisoned = true;
        }
        result
    }
}

impl ManageConnection for RedisConnectionManager {
    type Connection = PooledRedisConnection;
    type Error = RedisError;

    #[instrument(name = "redis.connect", skip_all)]
    fn connect(&self) -> Result<Self::Connection, Self::Error> {
        let connection = self.client.get_connection_with_timeout(REDIS_TIMEOUT)?;
        connection.set_read_timeout(Some(REDIS_TIMEOUT))?;
        connection.set_write_timeout(Some(REDIS_TIMEOUT))?;
        Ok(PooledRedisConnection {
            connection,
            poisoned: false,
        })
    }

    #[instrument(name = "redis.validate_connection", skip_all)]
    fn is_valid(&self, connection: &mut Self::Connection) -> Result<(), Self::Error> {
        match connection.query::<String>(&redis::cmd("PING"))? {
            response if response == "PONG" => Ok(()),
            _ => Err(RedisError::from((
                ErrorKind::Client,
                "Redis connection validation returned an unexpected response",
            ))),
        }
    }

    #[instrument(name = "redis.connection_broken", skip_all)]
    fn has_broken(&self, connection: &mut Self::Connection) -> bool {
        connection.poisoned || !connection.connection.is_open()
    }
}

struct RedisCache {
    pool: Pool<RedisConnectionManager>,
}

impl RedisCache {
    #[instrument(name = "redis.create_pool", skip(redis_url))]
    fn new(redis_url: &str) -> RedisResult<Self> {
        install_rustls_crypto_provider();

        let manager = RedisConnectionManager {
            client: redis::Client::open(redis_url)?,
        };
        let pool = Pool::builder()
            .max_size(REDIS_POOL_SIZE)
            .min_idle(Some(0))
            .connection_timeout(REDIS_TIMEOUT)
            .error_handler(Box::new(NopErrorHandler))
            .build_unchecked(manager);

        Ok(Self { pool })
    }

    #[instrument(name = "redis.check_cache", skip_all)]
    fn get(&self, key: &str) -> RedisResult<String> {
        let started = song_io_start();
        let result = self
            .connection()
            .and_then(|mut connection| connection.query(redis::cmd("GET").arg(key)));
        song_io_finish(SongStage::RedisRead, started, result.is_err());
        result.and_then(|value| decode_cache_entry(value, false))
    }

    #[instrument(name = "redis.check_cache_batch", skip_all, fields(count = keys.len()))]
    fn get_many(&self, keys: &[&str]) -> RedisResult<Vec<Option<String>>> {
        let started = song_io_start();
        let result = self.connection().and_then(|mut connection| {
            connection.query::<Vec<redis::Value>>(redis::cmd("MGET").arg(keys))
        });
        song_io_finish(SongStage::RedisRead, started, result.is_err());
        // Decode each reply independently so an unreadable value is only a miss for its key.
        Ok(result?
            .into_iter()
            .map(|value| decode_cache_entry(value, true).ok())
            .collect())
    }

    #[instrument(name = "redis.cache_response", skip_all)]
    fn set(&self, key: &str, response: &str) -> RedisResult<()> {
        let started = song_io_start();
        let result = self.connection().and_then(|mut connection| {
            connection.query(
                redis::cmd("SETEX")
                    .arg(key)
                    .arg(CACHE_TTL_SECONDS)
                    .arg(response),
            )
        });
        song_io_finish(SongStage::RedisWrite, started, result.is_err());
        result
    }

    #[instrument(name = "redis.get_pooled_connection", skip(self))]
    fn connection(&self) -> RedisResult<r2d2::PooledConnection<RedisConnectionManager>> {
        self.pool.get_timeout(REDIS_TIMEOUT).map_err(|error| {
            RedisError::from((
                ErrorKind::Io,
                "Timed out waiting for a Redis connection",
                error.to_string(),
            ))
        })
    }
}

#[instrument(skip_all, level = "trace")]
fn decode_cache_entry(value: redis::Value, spotify: bool) -> RedisResult<String> {
    let missing = matches!(value, redis::Value::Nil);
    let result = String::from_redis_value(value);
    match &result {
        _ if missing => song_cache_entry(CacheEntry::Miss),
        Ok(text) if spotify && text == "None" => song_cache_entry(CacheEntry::NegativeHit),
        Ok(_) if spotify => song_cache_entry(CacheEntry::Hit),
        // AniList records a hit only after validating the decoded value.
        Ok(_) => {}
        Err(_) => song_cache_entry(CacheEntry::Error),
    }
    result.map_err(Into::into)
}

static REDIS_CACHE: LazyLock<Result<RedisCache, String>> = LazyLock::new(|| {
    let redis_url = env::var(REDIS_URL)
        .map_err(|error| format!("Missing REDIS_URL environment variable: {error}"))?;
    RedisCache::new(&redis_url).map_err(|error| error.to_string())
});

#[instrument(name = "redis.get_cache", skip_all)]
fn redis_cache() -> RedisResult<&'static RedisCache> {
    REDIS_CACHE.as_ref().map_err(|error| {
        RedisError::from((
            ErrorKind::InvalidClientConfig,
            "Failed to configure Redis cache",
            error.clone(),
        ))
    })
}

#[instrument(name = "redis.check_cache", skip_all)]
pub fn check_cache(key: &str) -> RedisResult<String> {
    let cache = redis_cache().inspect_err(|_| song_cache_entry(CacheEntry::Error))?;
    cache.get(key)
}

#[instrument(name = "redis.check_cache_batch", skip_all, fields(count = keys.len()))]
pub fn check_cache_batch(keys: &[&str]) -> RedisResult<Vec<Option<String>>> {
    let cache = redis_cache().inspect_err(|_| song_cache_entry(CacheEntry::Error))?;
    cache.get_many(keys)
}

#[instrument(name = "redis.cache_response", skip_all)]
fn cache_response(key: &str, response: &str) -> RedisResult<()> {
    let started = song_io_start();
    let cache =
        redis_cache().inspect_err(|_| song_io_finish(SongStage::RedisWrite, started, true))?;
    cache.set(key, response)
}

#[instrument(name = "redis.try_cache_response", skip_all)]
pub fn try_to_cache_response(key: &str, response: &str) {
    match cache_response(key, response) {
        Ok(()) => {
            info!("Successfully cached Redis response");
        }
        Err(error) => {
            info!(kind = ?error.kind(), "Failed to cache Redis response");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::Instant,
    };
    use tracing::{Instrument, instrument::WithSubscriber};
    use tracing_subscriber::{filter::LevelFilter, prelude::*};

    use crate::commands::{
        BotCommand,
        latency::{spawn_song_blocking, tests::capture_logs, track},
    };

    struct MockRedis {
        address: String,
        accepted_connections: Arc<AtomicUsize>,
        commands: Arc<Mutex<Vec<String>>>,
        values: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        ttl: Arc<Mutex<Option<u64>>>,
        delay_next_get: Arc<AtomicBool>,
        stopping: Arc<AtomicBool>,
        server: Option<thread::JoinHandle<()>>,
    }

    impl MockRedis {
        #[instrument(skip_all)]
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock Redis");
            listener
                .set_nonblocking(true)
                .expect("make mock Redis nonblocking");
            let address = listener
                .local_addr()
                .expect("read mock Redis address")
                .to_string();
            let accepted_connections = Arc::new(AtomicUsize::new(0));
            let commands = Arc::new(Mutex::new(Vec::new()));
            let ttl = Arc::new(Mutex::new(None));
            let delay_next_get = Arc::new(AtomicBool::new(false));
            let stopping = Arc::new(AtomicBool::new(false));
            let values = Arc::new(Mutex::new(HashMap::new()));

            let server_connections = Arc::clone(&accepted_connections);
            let server_commands = Arc::clone(&commands);
            let server_ttl = Arc::clone(&ttl);
            let server_delay_next_get = Arc::clone(&delay_next_get);
            let server_stopping = Arc::clone(&stopping);
            let server_values = Arc::clone(&values);
            let server = thread::spawn(move || {
                while !server_stopping.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            server_connections.fetch_add(1, Ordering::Relaxed);
                            let commands = Arc::clone(&server_commands);
                            let values = Arc::clone(&server_values);
                            let ttl = Arc::clone(&server_ttl);
                            let delay_next_get = Arc::clone(&server_delay_next_get);
                            thread::spawn(move || {
                                serve_connection(stream, &commands, &values, &ttl, &delay_next_get);
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock Redis accept failed: {error}"),
                    }
                }
            });

            Self {
                address,
                accepted_connections,
                commands,
                values,
                ttl,
                delay_next_get,
                stopping,
                server: Some(server),
            }
        }

        fn url(&self) -> String {
            format!("redis://{}/", self.address)
        }

        #[instrument(skip_all)]
        fn insert(&self, key: &str, value: impl AsRef<[u8]>) {
            self.values
                .lock()
                .expect("lock mock values")
                .insert(key.to_string(), value.as_ref().to_vec());
        }

        fn delay_next_get(&self) {
            self.delay_next_get.store(true, Ordering::Relaxed);
        }
    }

    impl Drop for MockRedis {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(&self.address);
            if let Some(server) = self.server.take() {
                server.join().expect("stop mock Redis");
            }
        }
    }

    #[instrument(skip_all)]
    fn serve_connection(
        stream: TcpStream,
        commands: &Mutex<Vec<String>>,
        values: &Mutex<HashMap<String, Vec<u8>>>,
        ttl: &Mutex<Option<u64>>,
        delay_next_get: &AtomicBool,
    ) {
        let mut writer = stream.try_clone().expect("clone mock Redis stream");
        let mut reader = BufReader::new(stream);

        while let Some(command) = read_command(&mut reader) {
            let name = command[0].to_ascii_uppercase();
            if name != "CLIENT" {
                commands
                    .lock()
                    .expect("lock mock commands")
                    .push(name.clone());
            }
            match name.as_str() {
                "PING" => writer.write_all(b"+PONG\r\n").expect("reply to PING"),
                "CLIENT" => writer.write_all(b"+OK\r\n").expect("reply to CLIENT"),
                "GET" => {
                    if delay_next_get.swap(false, Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(2_100));
                    }
                    let values = values.lock().expect("lock mock values");
                    if write_bulk(&mut writer, values.get(&command[1]).map(Vec::as_slice)).is_err()
                    {
                        return; // The timeout test closes the socket before this delayed reply.
                    }
                }
                "MGET" => {
                    let values = values.lock().expect("lock mock values");
                    write!(writer, "*{}\r\n", command.len() - 1).expect("reply array length");
                    for key in &command[1..] {
                        write_bulk(&mut writer, values.get(key).map(Vec::as_slice))
                            .expect("reply to MGET");
                    }
                }
                "SETEX" => {
                    values
                        .lock()
                        .expect("lock mock values")
                        .insert(command[1].clone(), command[3].as_bytes().to_vec());
                    *ttl.lock().expect("lock mock TTL") =
                        Some(command[2].parse().expect("parse SETEX TTL"));
                    writer.write_all(b"+OK\r\n").expect("reply to SETEX");
                }
                command => panic!("unexpected Redis command: {command}"),
            }
        }
    }

    #[instrument(skip_all)]
    fn write_bulk(writer: &mut TcpStream, value: Option<&[u8]>) -> std::io::Result<()> {
        match value {
            Some(value) => {
                write!(writer, "${}\r\n", value.len())?;
                writer.write_all(value)?;
                writer.write_all(b"\r\n")
            }
            None => writer.write_all(b"$-1\r\n"),
        }
    }

    fn read_command(reader: &mut BufReader<TcpStream>) -> Option<Vec<String>> {
        let mut line = String::default();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let argument_count: usize = line.strip_prefix('*')?.trim().parse().ok()?;
        let mut command = Vec::with_capacity(argument_count);

        for _ in 0..argument_count {
            line.clear();
            reader.read_line(&mut line).ok()?;
            let length: usize = line.strip_prefix('$')?.trim().parse().ok()?;
            let mut argument = vec![0; length];
            reader.read_exact(&mut argument).ok()?;
            let mut crlf = [0; 2];
            reader.read_exact(&mut crlf).ok()?;
            command.push(String::from_utf8(argument).ok()?);
        }

        Some(command)
    }

    #[test]
    fn cache_hit_miss_write_ttl_and_connection_reuse() {
        let redis = MockRedis::start();
        let cache = RedisCache::new(&redis.url()).expect("create Redis cache");

        assert!(cache.get("missing").is_err());
        cache.set("key", "value").expect("write cached value");
        assert_eq!(cache.get("key").expect("read cached value"), "value");
        assert_eq!(*redis.ttl.lock().expect("lock mock TTL"), Some(18_000));
        assert_eq!(redis.accepted_connections.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[instrument(skip_all)]
    fn batch_read_preserves_positions_and_isolates_unreadable_values() {
        let redis = MockRedis::start();
        redis.insert("positive", "a cached URL");
        redis.insert("negative", "None");
        redis.insert("unreadable", [0xff]);
        let cache = RedisCache::new(&redis.url()).expect("create Redis cache");

        assert_eq!(
            cache
                .get_many(&["missing", "negative", "unreadable", "positive"])
                .expect("read cache batch"),
            [None, Some("None".into()), None, Some("a cached URL".into())]
        );
        assert_eq!(
            *redis.commands.lock().expect("lock mock commands"),
            ["PING", "MGET"]
        );
    }

    #[test]
    fn unavailable_redis_is_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve unavailable port");
        let url = format!("redis://{}/", listener.local_addr().expect("read address"));
        drop(listener);
        let cache = RedisCache::new(&url).expect("create Redis cache");

        let started = Instant::now();
        assert!(cache.get("key").is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn command_wait_is_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalled Redis");
        let url = format!("redis://{}/", listener.local_addr().expect("read address"));
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept stalled connection");
            thread::sleep(Duration::from_secs(3));
        });
        let cache = RedisCache::new(&url).expect("create Redis cache");

        let started = Instant::now();
        assert!(cache.get("key").is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        server.join().expect("stop stalled Redis");
    }

    #[tokio::test]
    #[instrument(skip_all)]
    async fn timed_out_connection_is_not_reused_and_song_logs_the_cache_error() {
        let redis = MockRedis::start();
        redis.insert("slow", "stale");
        redis.insert("fresh", "fresh");
        redis.insert("negative", "None");
        redis.delay_next_get();
        let cache = RedisCache::new(&redis.url()).expect("create Redis cache");

        let logs = capture_logs(
            async {
                track(BotCommand::Songs, Instant::now(), async {
                    spawn_song_blocking(move || {
                        assert_eq!(
                            tracing::Span::current().metadata().map(|meta| meta.name()),
                            Some("song_fixture")
                        );
                        assert!(cache.get("slow").is_err());
                        assert_eq!(
                            cache
                                .get_many(&["fresh", "negative", "absent"])
                                .expect("read fresh connection"),
                            [Some("fresh".into()), Some("None".into()), None],
                        );
                    })
                    .await
                    .expect("blocking cache work");
                })
                .instrument(tracing::info_span!("song_fixture"))
                .await;
            }
            .with_subscriber(tracing_subscriber::registry().with(LevelFilter::INFO)),
        )
        .await;

        assert_eq!(redis.accepted_connections.load(Ordering::Relaxed), 2);
        let fields = &logs[1].attributes;
        assert_eq!(fields["cache_read_errors"], 1_u64.into());
        assert_eq!(fields["cache_misses"], 1_u64.into());
        assert_eq!(fields["cache_hits"], 1_u64.into());
        assert_eq!(fields["cache_negative_hits"], 1_u64.into());
        assert!(
            fields["redis_read_ms"]
                .0
                .as_f64()
                .expect("numeric duration")
                >= 1_500.0
        );
        assert_eq!(fields["spotify_ms"], 0.0.into());
        assert_eq!(fields["redis_write_ms"], 0.0.into());
        thread::sleep(Duration::from_millis(150));
    }
}
