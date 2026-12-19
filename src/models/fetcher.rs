use crate::{
    commands::{
        anime::queries::{FETCH_ANIME, FETCH_ANIME_BY_ID},
        character::queries::{FETCH_CHARACTER, FETCH_CHARACTER_BY_ID},
        manga::queries::{FETCH_MANGA, FETCH_MANGA_BY_ID},
    },
    models::{
        anilist_character::Character, anilist_common::TitleVariant,
        character_id_response::FetchResponse as CharacterIdResponse,
        character_response::FetchResponse as CharacterResponse,
        id_response::FetchResponse as IdResponse, media_response::FetchResponse as MediaResponse,
        media_type::MediaType as Type, transformers::Transformers,
    },
    utils::{
        fetch_by_arguments::{
            fetch_by_id, fetch_by_name, fetch_by_raw_name, is_cacheable_character_search_response,
            is_cacheable_media_search_response,
        },
        redis::{check_cache, try_to_cache_response},
        requests::anilist::AniListClient,
    },
};

use redis::RedisResult;
use tokio::task;
use tracing::{debug, error, info, instrument};

pub struct AnimeConfig {
    argument: Argument,
    id_query: String,
    search_query: String,
}

pub struct MangaConfig {
    argument: Argument,
    id_query: String,
    search_query: String,
}

pub struct CharacterConfig {
    argument: Argument,
    id_query: String,
    search_query: String,
}

pub enum Argument {
    Id(u32),
    Search(String),
}

pub trait Response {
    fn new(argument: Argument) -> Self;
    fn get_argument(&self) -> &Argument;
    fn get_id_query(&self) -> String;
    fn get_search_query(&self) -> String;
}

#[instrument(
    name = "anilist.fetch_from_network_and_cache",
    skip(client, search_query),
    fields(cache_key = %cache_key, media_type = ?media_type, lookup_len = lookup_value.len())
)]
async fn fetch_from_network_and_cache(
    client: &AniListClient,
    search_query: String,
    lookup_value: String,
    cache_key: String,
    media_type: Type,
) -> Option<String> {
    fetch_from_network_and_cache_with_writer(
        client,
        search_query,
        lookup_value,
        cache_key,
        media_type,
        write_cached_anilist_response_async,
    )
    .await
}

#[instrument(
    name = "anilist.fetch_from_network_and_cache_with_writer",
    skip(client, search_query, write_cache),
    fields(cache_key = %cache_key, media_type = ?media_type, lookup_len = lookup_value.len())
)]
async fn fetch_from_network_and_cache_with_writer<W, Fut>(
    client: &AniListClient,
    search_query: String,
    lookup_value: String,
    cache_key: String,
    media_type: Type,
    write_cache: W,
) -> Option<String>
where
    W: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let response = match fetch_by_name(client, search_query, lookup_value).await {
        Ok(data) => data,
        Err(err) => {
            error!(error = %err, "Failed to fetch AniList data by name");
            return None;
        }
    };

    if is_cacheable_media_search_response(&response, media_type) {
        write_cache(cache_key, response.clone()).await;
    } else {
        info!(
            cache_key = %cache_key,
            "Skipping Redis cache write for empty or uncacheable AniList media search response"
        );
    }

    Some(response)
}

#[instrument(
    name = "anilist.fetch_raw_from_network_and_cache",
    skip(client, search_query),
    fields(cache_key = %cache_key, lookup_len = lookup_value.len())
)]
async fn fetch_raw_from_network_and_cache(
    client: &AniListClient,
    search_query: String,
    lookup_value: String,
    cache_key: String,
) -> Option<String> {
    fetch_raw_from_network_and_cache_with_writer(
        client,
        search_query,
        lookup_value,
        cache_key,
        write_cached_anilist_response_async,
    )
    .await
}

#[instrument(
    name = "anilist.fetch_raw_from_network_and_cache_with_writer",
    skip(client, search_query, write_cache),
    fields(cache_key = %cache_key, lookup_len = lookup_value.len())
)]
async fn fetch_raw_from_network_and_cache_with_writer<W, Fut>(
    client: &AniListClient,
    search_query: String,
    lookup_value: String,
    cache_key: String,
    write_cache: W,
) -> Option<String>
where
    W: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let response = match fetch_by_raw_name(client, search_query, lookup_value).await {
        Ok(data) => data,
        Err(err) => {
            error!(error = %err, "Failed to fetch AniList data by raw name");
            return None;
        }
    };

    if is_cacheable_character_search_response(&response) {
        write_cache(cache_key, response.clone()).await;
    } else {
        info!(
            cache_key = %cache_key,
            "Skipping Redis cache write for empty or uncacheable AniList character search response"
        );
    }

    Some(response)
}

#[instrument(
    name = "anilist.write_cache_async",
    skip(cache_key, response),
    fields(cache_key = %cache_key)
)]
async fn write_cached_anilist_response_async(cache_key: String, response: String) {
    let cache_key_for_write = cache_key.clone();
    if let Err(err) =
        task::spawn_blocking(move || write_cached_anilist_response(cache_key_for_write, response))
            .await
    {
        error!(error = %err, cache_key = %cache_key, "Failed to cache AniList response");
    }
}

#[instrument(name = "anilist.read_cache_blocking", skip(cache_key), fields(cache_key = %cache_key))]
fn read_cached_anilist_response(cache_key: String) -> RedisResult<String> {
    check_cache(&cache_key)
}

#[instrument(name = "anilist.write_cache_blocking", skip(cache_key, response), fields(cache_key = %cache_key))]
fn write_cached_anilist_response(cache_key: String, response: String) {
    try_to_cache_response(&cache_key, &response)
}

#[instrument(name = "anilist.fetch", skip(client, response_config), fields(media_type = ?media_type))]
pub async fn fetch<
    T: serde::de::DeserializeOwned + Transformers + std::fmt::Debug + std::clone::Clone,
>(
    client: &AniListClient,
    response_config: &impl Response,
    media_type: Type,
) -> Option<(T, TitleVariant)> {
    match response_config.get_argument() {
        Argument::Id(value) => {
            let fetched_data =
                match fetch_by_id(client, response_config.get_id_query(), *value).await {
                    Ok(data) => data,
                    Err(err) => {
                        error!(error = %err, id = *value, "Failed to fetch AniList data by id");
                        return None;
                    }
                };
            let fetch_response: IdResponse<T> = match serde_json::from_str(&fetched_data) {
                Ok(response) => response,
                Err(err) => {
                    error!(error = %err, "Failed to deserialize AniList id response");
                    return None;
                }
            };
            debug!("Deserialized response: {:#?}", fetch_response);
            // ID lookups bypass fuzzy matching, so we have no signal about
            // which variant the user prefers — default to Romaji to preserve
            // the existing primary-title behaviour.
            fetch_response
                .data
                .and_then(|data| data.media)
                .map(|media| (media, TitleVariant::Romaji))
        }
        Argument::Search(value) => {
            let cache_key = format!("{}:{value}", media_type.as_ref());
            let cache_key_for_lookup = cache_key.clone();
            let search_query = response_config.get_search_query();
            let lookup_value = value.to_string();

            let fetched_data = match task::spawn_blocking(move || {
                read_cached_anilist_response(cache_key_for_lookup)
            })
            .await
            {
                Ok(Ok(cached_value)) => {
                    info!("Cache hit for {:#?}", cache_key);
                    cached_value
                }
                Ok(Err(err)) => {
                    info!("Cache miss for {:#?} with error {:#?}", cache_key, err);
                    fetch_from_network_and_cache(
                        client,
                        search_query.clone(),
                        lookup_value.clone(),
                        cache_key.clone(),
                        media_type.clone(),
                    )
                    .await?
                }
                Err(err) => {
                    error!(error = %err, "Failed to read AniList cache");
                    fetch_from_network_and_cache(
                        client,
                        search_query,
                        lookup_value,
                        cache_key.clone(),
                        media_type.clone(),
                    )
                    .await?
                }
            };
            let fetch_response: MediaResponse<T> = match serde_json::from_str(&fetched_data) {
                Ok(response) => response,
                Err(err) => {
                    error!(error = %err, "Failed to deserialize AniList search response");
                    return None;
                }
            };
            debug!("Deserialized response: {:#?}", fetch_response);
            let result = fetch_response.fuzzy_match(value, media_type);
            debug!("Fuzzy Response: {:#?}", result);
            result
        }
    }
}

#[instrument(name = "anilist.fetch_character", skip(client, response_config))]
pub async fn fetch_character(
    client: &AniListClient,
    response_config: &impl Response,
    allow_spoilers: bool,
) -> Option<Character> {
    match response_config.get_argument() {
        Argument::Id(value) => {
            let fetched_data = match fetch_by_id(client, response_config.get_id_query(), *value)
                .await
            {
                Ok(data) => data,
                Err(err) => {
                    error!(error = %err, id = *value, "Failed to fetch AniList character data by id");
                    return None;
                }
            };
            let fetch_response: CharacterIdResponse<Character> =
                match serde_json::from_str(&fetched_data) {
                    Ok(response) => response,
                    Err(err) => {
                        error!(error = %err, "Failed to deserialize AniList character id response");
                        return None;
                    }
                };
            debug!("Deserialized character id response: {:#?}", fetch_response);
            fetch_response.data.and_then(|data| data.character)
        }
        Argument::Search(value) => {
            let cache_key = format!("character:v2:{value}");
            let cache_key_for_lookup = cache_key.clone();
            let search_query = response_config.get_search_query();
            let lookup_value = value.to_string();

            let fetched_data = match task::spawn_blocking(move || {
                read_cached_anilist_response(cache_key_for_lookup)
            })
            .await
            {
                Ok(Ok(cached_value)) => {
                    info!("Cache hit for {:#?}", cache_key);
                    cached_value
                }
                Ok(Err(err)) => {
                    info!("Cache miss for {:#?} with error {:#?}", cache_key, err);
                    fetch_raw_from_network_and_cache(
                        client,
                        search_query.clone(),
                        lookup_value.clone(),
                        cache_key.clone(),
                    )
                    .await?
                }
                Err(err) => {
                    error!(error = %err, "Failed to read AniList character cache");
                    fetch_raw_from_network_and_cache(
                        client,
                        search_query,
                        lookup_value,
                        cache_key.clone(),
                    )
                    .await?
                }
            };
            let fetch_response: CharacterResponse = match serde_json::from_str(&fetched_data) {
                Ok(response) => response,
                Err(err) => {
                    error!(error = %err, "Failed to deserialize AniList character search response");
                    return None;
                }
            };
            debug!(
                "Deserialized character search response: {:#?}",
                fetch_response
            );
            fetch_response.fuzzy_match(value, allow_spoilers)
        }
    }
}

impl Response for AnimeConfig {
    fn new(argument: Argument) -> AnimeConfig {
        AnimeConfig {
            argument,
            id_query: FETCH_ANIME_BY_ID.to_string(),
            search_query: FETCH_ANIME.to_string(),
        }
    }

    fn get_argument(&self) -> &Argument {
        &self.argument
    }

    fn get_id_query(&self) -> String {
        self.id_query.to_owned()
    }

    fn get_search_query(&self) -> String {
        self.search_query.to_owned()
    }
}

impl Response for MangaConfig {
    fn new(argument: Argument) -> MangaConfig {
        MangaConfig {
            argument,
            id_query: FETCH_MANGA_BY_ID.to_string(),
            search_query: FETCH_MANGA.to_string(),
        }
    }

    fn get_argument(&self) -> &Argument {
        &self.argument
    }

    fn get_id_query(&self) -> String {
        self.id_query.to_owned()
    }

    fn get_search_query(&self) -> String {
        self.search_query.to_owned()
    }
}

impl Response for CharacterConfig {
    fn new(argument: Argument) -> CharacterConfig {
        CharacterConfig {
            argument,
            id_query: FETCH_CHARACTER_BY_ID.to_string(),
            search_query: FETCH_CHARACTER.to_string(),
        }
    }

    fn get_argument(&self) -> &Argument {
        &self.argument
    }

    fn get_id_query(&self) -> String {
        self.id_query.to_owned()
    }

    fn get_search_query(&self) -> String {
        self.search_query.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[instrument(name = "anilist.fetcher.test.spawn_mock_anilist", skip(body))]
    async fn spawn_mock_anilist(
        body: &'static str,
    ) -> (AniListClient, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock AniList server");
        let address = listener.local_addr().expect("read mock AniList address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept mock AniList request");
            let mut request_buf = [0_u8; 4096];
            let _ = socket.read(&mut request_buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write mock AniList response");
        });

        let client = AniListClient::new(
            format!("http://{address}/graphql")
                .parse()
                .expect("valid mock URL"),
            Duration::from_secs(2),
        )
        .expect("create mock AniList client");

        (client, server)
    }

    #[tokio::test]
    #[instrument]
    async fn media_search_caches_non_empty_response() {
        let payload = r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_for_closure = Arc::clone(&writes);

        let result = fetch_from_network_and_cache_with_writer(
            &client,
            FETCH_ANIME.to_string(),
            "frieren".to_string(),
            "Anime:frieren".to_string(),
            Type::Anime,
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert_eq!(
            *writes.lock().expect("lock writes"),
            vec![("Anime:frieren".to_string(), payload.to_string())]
        );
    }

    #[tokio::test]
    #[instrument]
    async fn media_search_skips_caching_empty_response() {
        let payload = r#"{"data":{"Page":{"media":[]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_for_closure = Arc::clone(&writes);

        let result = fetch_from_network_and_cache_with_writer(
            &client,
            FETCH_MANGA.to_string(),
            "frieren".to_string(),
            "Manga:frieren".to_string(),
            Type::Manga,
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert!(writes.lock().expect("lock writes").is_empty());
    }

    #[tokio::test]
    #[instrument]
    async fn media_search_skips_caching_wrong_media_type_only_response() {
        let payload = r#"{"data":{"Page":{"media":[{"id":2,"type":"MANGA"}]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_for_closure = Arc::clone(&writes);

        let result = fetch_from_network_and_cache_with_writer(
            &client,
            FETCH_ANIME.to_string(),
            "manga-only-title".to_string(),
            "Anime:manga-only-title".to_string(),
            Type::Anime,
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert!(writes.lock().expect("lock writes").is_empty());
    }

    #[tokio::test]
    #[instrument]
    async fn media_search_skips_caching_graphql_error_response() {
        let payload = r#"{"data":null,"errors":[{"message":"Search temporarily unavailable"}]}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_for_closure = Arc::clone(&writes);

        let result = fetch_from_network_and_cache_with_writer(
            &client,
            FETCH_ANIME.to_string(),
            "frieren".to_string(),
            "Anime:frieren".to_string(),
            Type::Anime,
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert!(writes.lock().expect("lock writes").is_empty());
    }

    #[tokio::test]
    #[instrument]
    async fn character_search_caches_non_empty_response() {
        let payload = r#"{"data":{"Page":{"characters":[{"id":40}]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_for_closure = Arc::clone(&writes);

        let result = fetch_raw_from_network_and_cache_with_writer(
            &client,
            FETCH_CHARACTER.to_string(),
            "luffy".to_string(),
            "character:v2:luffy".to_string(),
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert_eq!(
            *writes.lock().expect("lock writes"),
            vec![("character:v2:luffy".to_string(), payload.to_string())]
        );
    }

    #[tokio::test]
    #[instrument]
    async fn character_search_skips_caching_empty_response() {
        let payload = r#"{"data":{"Page":{"characters":[]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_for_closure = Arc::clone(&writes);

        let result = fetch_raw_from_network_and_cache_with_writer(
            &client,
            FETCH_CHARACTER.to_string(),
            "luffy".to_string(),
            "character:v2:luffy".to_string(),
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert!(writes.lock().expect("lock writes").is_empty());
    }
}
