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
            fetch_by_id, fetch_by_name_with_degradation, fetch_by_raw_name,
            is_cacheable_character_search_response, is_cacheable_media_search_response,
        },
        redis::{check_cache, try_to_cache_response},
        requests::anilist::{AniListClient, AniListRequestError},
    },
};

use redis::RedisResult;
use serde::de::DeserializeOwned;
use tokio::task;
use tracing::{debug, error, info, instrument, warn};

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

#[instrument(name = "anilist.fetch_cached_search", skip(fetch, is_cacheable))]
async fn fetch_search<T: DeserializeOwned>(
    cache_key: Option<String>,
    fetch: impl Future<Output = Result<(String, bool), AniListRequestError>>,
    is_cacheable: impl Fn(&str) -> bool,
) -> Option<T> {
    if let Some(lookup_key) = cache_key.clone() {
        match task::spawn_blocking(move || read_cached_anilist_response(lookup_key)).await {
            Ok(Ok(cached)) => {
                if is_cacheable(&cached)
                    && let Ok(response) = serde_json::from_str(&cached)
                {
                    info!("AniList search cache hit");
                    return Some(response);
                }
                warn!("Ignoring unusable AniList search cache entry");
            }
            Ok(Err(err)) => info!(error = %err, "AniList search cache miss"),
            Err(err) => error!(error = %err, "Failed to read AniList search cache"),
        }
    }

    let (raw, degraded) = match fetch.await {
        Ok(data) => data,
        Err(err) => {
            error!(error = %err, "Failed to fetch AniList search response");
            return None;
        }
    };
    let response = match serde_json::from_str(&raw) {
        Ok(response) => response,
        Err(err) => {
            error!(error = %err, "Failed to deserialize AniList search response");
            return None;
        }
    };
    if let Some(cache_key) = cache_key {
        if !degraded && is_cacheable(&raw) {
            write_cached_anilist_response_async(cache_key, raw).await;
        } else {
            info!("Skipping Redis cache write for empty or uncacheable AniList search response");
        }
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
    use_cache: bool,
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
            let fetch_response: MediaResponse<T> = fetch_search(
                use_cache.then(|| format!("{}:{value}", media_type.as_ref())),
                fetch_by_name_with_degradation(
                    client,
                    response_config.get_search_query(),
                    value.clone(),
                ),
                |raw| is_cacheable_media_search_response(raw, media_type.clone()),
            )
            .await?;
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
    use_cache: bool,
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
            let fetch_response: CharacterResponse = fetch_search(
                use_cache.then(|| format!("character:v2:{value}")),
                async {
                    fetch_by_raw_name(client, response_config.get_search_query(), value.clone())
                        .await
                        .map(|body| (body, false))
                },
                is_cacheable_character_search_response,
            )
            .await?;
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
