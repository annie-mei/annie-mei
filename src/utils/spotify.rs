use crate::{
    commands::latency::{SongStage, song_io_finish, song_io_start},
    models::mal_response::ParsedSong,
    utils::{
        redis::{check_cache_batch, try_to_cache_response},
        statics::{SPOTIFY_CLIENT_ID, SPOTIFY_CLIENT_SECRET},
    },
};

use rspotify::{
    ClientCredsSpotify, ClientError, Credentials,
    http::HttpError,
    model::{Country, Market, SearchResult, SearchType},
    prelude::*,
};

use std::{collections::HashMap, env};
use tracing::{error, info, instrument};

const MAX_AUTHENTICATION_ATTEMPTS: usize = 2;

enum SearchOutcome {
    Found(String),
    NotFound,
    Failed,
}

trait SpotifyBackend {
    fn read_cache(&mut self, keys: &[&str]) -> Vec<Option<String>>;
    fn authenticate(&mut self) -> bool;
    fn search(&mut self, song_name: &str, artist_name: &str) -> SearchOutcome;
    fn write_cache(&mut self, key: &str, value: &str);
}

#[derive(Default)]
struct DefaultSpotifyBackend {
    client: Option<ClientCredsSpotify>,
}

impl SpotifyBackend for DefaultSpotifyBackend {
    #[instrument(name = "spotify.backend.read_cache", skip_all, fields(count = keys.len()))]
    fn read_cache(&mut self, keys: &[&str]) -> Vec<Option<String>> {
        match check_cache_batch(keys) {
            Ok(values) => values,
            Err(err) => {
                info!(kind = ?err.kind(), "Spotify cache batch unavailable");
                vec![None; keys.len()]
            }
        }
    }

    #[instrument(name = "spotify.backend.authenticate", skip(self))]
    fn authenticate(&mut self) -> bool {
        let spotify = get_spotify_client();
        let started = song_io_start();
        let result = spotify.request_token();
        song_io_finish(SongStage::Spotify, started, result.is_err());
        if let Err(err) = result {
            let (kind, status) = spotify_error_fields(&err);
            error!(
                error_kind = kind,
                http_status = status,
                "Failed to request Spotify token"
            );
            return false;
        }

        self.client = Some(spotify);
        true
    }

    #[instrument(name = "spotify.backend.search", skip_all)]
    fn search(&mut self, song_name: &str, artist_name: &str) -> SearchOutcome {
        let Some(spotify) = self.client.as_ref() else {
            return SearchOutcome::Failed;
        };

        let started = song_io_start();
        let result = send_search_request(spotify, song_name, artist_name);
        song_io_finish(SongStage::Spotify, started, result.is_err());
        match result {
            Ok(search_result) => match get_url_from_search_result(search_result) {
                Some(url) => SearchOutcome::Found(url),
                None => SearchOutcome::NotFound,
            },
            Err(err) => {
                let (kind, status) = spotify_error_fields(&err);
                info!(
                    error_kind = kind,
                    http_status = status,
                    "Spotify track search failed"
                );
                SearchOutcome::Failed
            }
        }
    }

    #[instrument(name = "spotify.backend.write_cache", skip(self, key, value), fields(key_len = key.len(), value_len = value.len()))]
    fn write_cache(&mut self, key: &str, value: &str) {
        try_to_cache_response(key, value);
    }
}

// Only record allowlisted fields. Client errors can contain request URLs or response data.
#[instrument(skip_all)]
fn spotify_error_fields(error: &ClientError) -> (&'static str, Option<u16>) {
    match error {
        ClientError::Http(error) => match error.as_ref() {
            HttpError::StatusCode(response) => ("http_status", Some(response.status())),
            HttpError::Transport(_) => ("transport", None),
            HttpError::Io(_) => ("response_io", None),
        },
        ClientError::InvalidToken => ("invalid_token", None),
        ClientError::ParseJson(_) => ("invalid_json", None),
        _ => ("client", None),
    }
}

#[instrument(name = "spotify.get_client", skip_all)]
fn get_spotify_client() -> ClientCredsSpotify {
    let client_id =
        env::var(SPOTIFY_CLIENT_ID).expect("Expected a spotify client id in the environment");
    let client_secret = env::var(SPOTIFY_CLIENT_SECRET)
        .expect("Expected a spotify client secret in the environment");
    let credentials = Credentials {
        id: client_id,
        secret: Some(client_secret),
    };
    let spotify = ClientCredsSpotify::new(credentials);
    info!("Spotify client established");
    spotify
}

#[instrument(name = "spotify.send_search_request", skip_all)]
fn send_search_request(
    spotify: &ClientCredsSpotify,
    song_name: &str,
    artist_name: &str,
) -> Result<SearchResult, rspotify::ClientError> {
    // rspotify's blocking ureq client applies a 10-second deadline to each
    // token and API request.
    spotify.search(
        format!("track:{song_name} artist:{artist_name}").as_str(),
        SearchType::Track,
        Some(Market::Country(Country::UnitedStates)),
        None,
        Some(5),
        None,
    )
}

#[instrument(name = "spotify.extract_track_url", skip(search_result))]
fn get_url_from_search_result(search_result: SearchResult) -> Option<String> {
    if let SearchResult::Tracks(page) = search_result {
        // Gets URL for top result
        if !page.items.is_empty() {
            let track = &page.items[0];
            info!("Found Spotify track");
            return Some(track.external_urls["spotify"].to_owned());
        }
        None
    } else {
        info!("Something else");
        None
    }
}

#[instrument(name = "spotify.search_song", skip_all)]
fn search_song<B: SpotifyBackend>(
    backend: &mut B,
    romaji_name: &str,
    kana_name: Option<&str>,
    artist_name: &str,
) -> Option<String> {
    match backend.search(romaji_name, artist_name) {
        SearchOutcome::Found(url) => Some(url),
        SearchOutcome::NotFound => match kana_name {
            Some(kana_name) => match backend.search(kana_name, artist_name) {
                SearchOutcome::Found(url) => Some(url),
                SearchOutcome::NotFound | SearchOutcome::Failed => None,
            },
            None => None,
        },
        SearchOutcome::Failed => None,
    }
}

#[instrument(name = "spotify.enrich_songs_backend", skip(songs, backend), fields(count = songs.len()))]
fn enrich_songs_with_backend<B: SpotifyBackend>(songs: &mut [ParsedSong], backend: &mut B) {
    // Keep the historical cache key format for compatibility.
    let song_keys: Vec<_> = songs
        .iter()
        .map(|song| {
            song.artist_names
                .as_deref()
                .map(|artist| format!("{}:{:#?}:{}", song.romaji_name, song.kana_name, artist))
        })
        .collect();
    let mut keys: Vec<_> = song_keys.iter().filter_map(Option::as_deref).collect();
    if keys.is_empty() {
        return;
    }
    keys.sort_unstable();
    keys.dedup();

    // An absent entry is a miss. A present entry with no URL is a negative hit.
    let cached = backend.read_cache(&keys);
    let mut resolved: HashMap<_, _> = keys
        .into_iter()
        .zip(cached)
        .filter_map(|(key, value)| value.map(|value| (key, (value != "None").then_some(value))))
        .collect();
    let mut authentication = None;
    let mut authentication_attempts = 0;

    for (song, cache_key) in songs.iter_mut().zip(&song_keys) {
        let (Some(artist), Some(cache_key)) = (song.artist_names.as_deref(), cache_key.as_deref())
        else {
            continue;
        };
        if let Some(url) = resolved.get(cache_key) {
            song.spotify_url = url.clone();
            continue;
        }

        let authenticated = match authentication {
            Some(true) => true,
            _ if authentication_attempts < MAX_AUTHENTICATION_ATTEMPTS => {
                authentication_attempts += 1;
                let authenticated = backend.authenticate();
                authentication = Some(authenticated);
                authenticated
            }
            _ => false,
        };
        if !authenticated {
            // No Spotify lookup occurred, so do not turn a transient token
            // failure into a five-hour negative cache entry.
            song.spotify_url = None;
            continue;
        }

        let url = search_song(
            backend,
            &song.romaji_name,
            song.kana_name.as_deref(),
            artist,
        );

        backend.write_cache(cache_key, url.as_deref().unwrap_or("None"));
        resolved.insert(cache_key, url.clone());
        song.spotify_url = url;
    }
}

/// Fill in `spotify_url` for each [`ParsedSong`] that has an artist.
///
/// One client and access token are reused for all uncached songs and kana
/// fallbacks in this batch. This performs synchronous Spotify + Redis I/O and
/// is intended to run inside `spawn_blocking`.
#[instrument(name = "spotify.enrich_songs", skip(songs), fields(count = songs.len()))]
pub fn enrich_songs_with_spotify(songs: &mut [ParsedSong]) {
    enrich_songs_with_backend(songs, &mut DefaultSpotifyBackend::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct FakeBackend {
        cache: HashMap<String, String>,
        cached_writes: Vec<(String, String)>,
        authentication_count: usize,
        authentication_results: VecDeque<bool>,
        searches: Vec<(String, String)>,
        search_results: VecDeque<SearchOutcome>,
    }

    impl SpotifyBackend for FakeBackend {
        #[instrument(skip_all)]
        fn read_cache(&mut self, keys: &[&str]) -> Vec<Option<String>> {
            keys.iter()
                .map(|key| self.cache.get(*key).cloned())
                .collect()
        }

        fn authenticate(&mut self) -> bool {
            self.authentication_count += 1;
            self.authentication_results.pop_front().unwrap_or(true)
        }

        fn search(&mut self, song_name: &str, artist_name: &str) -> SearchOutcome {
            self.searches
                .push((song_name.to_string(), artist_name.to_string()));
            self.search_results
                .pop_front()
                .unwrap_or(SearchOutcome::NotFound)
        }

        fn write_cache(&mut self, key: &str, value: &str) {
            self.cached_writes
                .push((key.to_string(), value.to_string()));
        }
    }

    fn song(romaji_name: &str, kana_name: Option<&str>, artist: &str) -> ParsedSong {
        ParsedSong {
            display_number: 1,
            song_name: romaji_name.to_string(),
            romaji_name: romaji_name.to_string(),
            kana_name: kana_name.map(str::to_string),
            artist_names: Some(artist.to_string()),
            episode_numbers: None,
            spotify_url: None,
        }
    }

    #[test]
    fn enrichment_authenticates_once_for_multiple_songs() {
        let mut songs = vec![
            song("First", None, "Artist A"),
            song("Second", None, "Artist B"),
        ];
        let mut backend = FakeBackend {
            search_results: VecDeque::from([
                SearchOutcome::Found("https://spotify/first".to_string()),
                SearchOutcome::Found("https://spotify/second".to_string()),
            ]),
            ..Default::default()
        };

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(backend.authentication_count, 1);
        assert_eq!(backend.searches.len(), 2);
        assert_eq!(
            songs[0].spotify_url.as_deref(),
            Some("https://spotify/first")
        );
        assert_eq!(
            songs[1].spotify_url.as_deref(),
            Some("https://spotify/second")
        );
    }

    #[test]
    fn kana_fallback_reuses_authenticated_client() {
        let mut songs = vec![song("Romaji", Some("かな"), "Artist")];
        let mut backend = FakeBackend {
            search_results: VecDeque::from([
                SearchOutcome::NotFound,
                SearchOutcome::Found("https://spotify/kana".to_string()),
            ]),
            ..Default::default()
        };

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(backend.authentication_count, 1);
        assert_eq!(
            backend.searches,
            [
                ("Romaji".to_string(), "Artist".to_string()),
                ("かな".to_string(), "Artist".to_string())
            ]
        );
        assert_eq!(
            songs[0].spotify_url.as_deref(),
            Some("https://spotify/kana")
        );
    }

    #[test]
    #[instrument(skip_all)]
    fn cache_hits_skip_authentication_and_preserve_negative_entries() {
        let mut songs = vec![
            song("Found", None, "Artist"),
            song("Missing", None, "Artist"),
        ];
        let mut backend = FakeBackend::default();
        backend.cache.insert(
            "Found:None:Artist".to_string(),
            "https://spotify/cached".to_string(),
        );
        backend
            .cache
            .insert("Missing:None:Artist".to_string(), "None".to_string());

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(backend.authentication_count, 0);
        assert!(backend.searches.is_empty());
        assert_eq!(
            songs[0].spotify_url.as_deref(),
            Some("https://spotify/cached")
        );
        assert!(songs[1].spotify_url.is_none());
    }

    #[test]
    #[instrument(skip_all)]
    fn duplicate_cold_songs_reuse_results_when_cache_writes_do_not_stick() {
        let mut songs = vec![
            song("Zulu", Some("かな"), "Artist"),
            song("Alpha", None, "Artist"),
            song("Alpha", None, "Artist"),
            song("Zulu", Some("かな"), "Artist"),
        ];
        let mut backend = FakeBackend {
            search_results: VecDeque::from([
                SearchOutcome::NotFound,
                SearchOutcome::Found("https://spotify/kana".into()),
                SearchOutcome::NotFound,
            ]),
            ..Default::default()
        };

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(
            songs
                .iter()
                .map(|song| song.spotify_url.as_deref())
                .collect::<Vec<_>>(),
            [
                Some("https://spotify/kana"),
                None,
                None,
                Some("https://spotify/kana")
            ]
        );
        assert_eq!(backend.cached_writes.len(), 2);
        assert_eq!(backend.searches.len(), 3);
    }

    #[test]
    fn failed_lookup_does_not_prevent_later_songs_from_succeeding() {
        let mut songs = vec![
            song("First", None, "Artist"),
            song("Second", None, "Artist"),
        ];
        let mut backend = FakeBackend {
            search_results: VecDeque::from([
                SearchOutcome::Failed,
                SearchOutcome::Found("https://spotify/second".to_string()),
            ]),
            ..Default::default()
        };

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(backend.authentication_count, 1);
        assert!(songs[0].spotify_url.is_none());
        assert_eq!(
            songs[1].spotify_url.as_deref(),
            Some("https://spotify/second")
        );
        assert_eq!(
            backend.cached_writes[0],
            ("First:None:Artist".to_string(), "None".to_string())
        );
    }

    #[test]
    fn failed_authentication_does_not_write_negative_cache_entries() {
        let mut songs = vec![
            song("First", None, "Artist"),
            song("Second", None, "Artist"),
        ];
        let mut backend = FakeBackend {
            authentication_results: VecDeque::from([false, false]),
            ..Default::default()
        };

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(backend.authentication_count, MAX_AUTHENTICATION_ATTEMPTS);
        assert!(backend.searches.is_empty());
        assert!(backend.cached_writes.is_empty());
        assert!(songs.iter().all(|song| song.spotify_url.is_none()));
    }

    #[test]
    fn transient_authentication_failure_retries_once_and_reuses_recovered_client() {
        let mut songs = vec![
            song("First", None, "Artist"),
            song("Second", None, "Artist"),
            song("Third", None, "Artist"),
        ];
        let mut backend = FakeBackend {
            authentication_results: VecDeque::from([false, true]),
            search_results: VecDeque::from([
                SearchOutcome::Found("https://spotify/second".to_string()),
                SearchOutcome::Found("https://spotify/third".to_string()),
            ]),
            ..Default::default()
        };

        enrich_songs_with_backend(&mut songs, &mut backend);

        assert_eq!(backend.authentication_count, 2);
        assert!(songs[0].spotify_url.is_none());
        assert_eq!(
            songs[1].spotify_url.as_deref(),
            Some("https://spotify/second")
        );
        assert_eq!(
            songs[2].spotify_url.as_deref(),
            Some("https://spotify/third")
        );
        assert_eq!(backend.cached_writes.len(), 2);
    }
}
