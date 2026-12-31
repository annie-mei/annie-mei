use crate::utils::formatter::{bold, linker};

use std::{collections::HashSet, fmt::Write};

use serde::Deserialize;
use tracing::instrument;

#[derive(Deserialize, Debug, Clone)]
pub struct MalResponse {
    id: u32,
    title: String,
    #[serde(default)]
    main_picture: MalPicture,
    opening_themes: Option<Vec<SongInfo>>,
    ending_themes: Option<Vec<SongInfo>>,
}

#[derive(Deserialize, Debug, Clone, Default)]
struct MalPicture {
    medium: Option<String>,
    large: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
struct SongInfo {
    #[allow(dead_code)]
    id: u32,
    #[allow(dead_code)]
    anime_id: u32,
    text: String,
}

/// A song parsed from a MAL response with metadata extracted from the raw text.
/// The `spotify_url` field is left as `None` during parsing and filled in
/// separately by the Spotify enrichment step.
#[derive(Debug, Clone)]
pub struct ParsedSong {
    pub display_number: u32,
    pub song_name: String,
    pub romaji_name: String,
    pub kana_name: Option<String>,
    pub artist_names: Option<String>,
    pub episode_numbers: Option<String>,
    pub spotify_url: Option<String>,
}

impl MalResponse {
    /// Parse opening themes into [`ParsedSong`] values without performing any I/O.
    #[instrument(name = "mal_response.parse_openings", skip(self))]
    pub fn parse_openings(&self) -> Vec<ParsedSong> {
        Self::truncate_and_parse(self.opening_themes.clone())
    }

    /// Parse ending themes into [`ParsedSong`] values without performing any I/O.
    #[instrument(name = "mal_response.parse_endings", skip(self))]
    pub fn parse_endings(&self) -> Vec<ParsedSong> {
        Self::truncate_and_parse(self.ending_themes.clone())
    }

    #[instrument(name = "mal_response.truncate_and_parse", skip(songs))]
    fn truncate_and_parse(songs: Option<Vec<SongInfo>>) -> Vec<ParsedSong> {
        match songs {
            None => vec![],
            Some(mut songs_list) => {
                // Only use first 10 entries, because discord hates large embeds
                songs_list.truncate(10);
                Self::parse_songs(songs_list)
            }
        }
    }

    #[instrument(name = "mal_response.parse_songs", skip(songs), fields(count = songs.len()))]
    fn parse_songs(songs: Vec<SongInfo>) -> Vec<ParsedSong> {
        let mut result = vec![];
        let mut seen_numbers: HashSet<u32> = HashSet::new();

        for (index, song) in songs.iter().enumerate() {
            let song_number = Self::get_song_number(&song.text);

            if let Some(num) = song_number {
                if seen_numbers.contains(&num) {
                    continue;
                }
                seen_numbers.insert(num);
            }

            let (song_name, metadata) = Self::split_song_title(&song.text)
                .unwrap_or(("No information available", &song.text));
            let (romaji_name, kana_name) = if let Some((romaji, rest)) = song_name.split_once('(') {
                // An unclosed annotation still leaves a usable romanized search
                // title; only a closing parenthesis completes the kana.
                let kana_name = rest.split_once(')').map(|(kana, _)| kana.to_string());
                (romaji, kana_name)
            } else {
                (song_name, None)
            };
            let artist_names = Self::get_artist_names(metadata);
            let episode_numbers = Self::get_episode_numbers(metadata);

            result.push(ParsedSong {
                display_number: song_number.unwrap_or((index + 1) as u32),
                song_name: song_name.to_string(),
                romaji_name: romaji_name.to_string(),
                kana_name,
                artist_names,
                episode_numbers,
                spotify_url: None,
            });
        }

        result
    }

    /// Format a slice of [`ParsedSong`] values into the Discord display string.
    /// Spotify URLs, if present, are rendered as hyperlinks on the song name.
    #[instrument(name = "mal_response.format_parsed_songs", skip(songs))]
    pub fn format_parsed_songs(songs: &[ParsedSong]) -> String {
        if songs.is_empty() {
            return "No theme songs listed yet.".to_string();
        }

        let mut lines: Vec<String> = Vec::with_capacity(songs.len());

        for song in songs {
            let mut line = format!("{}. ", song.display_number);

            match &song.spotify_url {
                Some(url) => {
                    write!(line, "{}", linker(&bold(&song.song_name), url)).unwrap();
                }
                None => {
                    write!(line, "{}", song.song_name).unwrap();
                }
            }

            if let Some(ref artists) = song.artist_names {
                write!(line, " by {}", artists).unwrap();
            }

            if let Some(ref episodes) = song.episode_numbers {
                write!(line, " · {}", episodes).unwrap();
            }

            lines.push(line);
        }

        lines.join("\n")
    }

    #[instrument(name = "mal_response.split_song_title", skip(song))]
    fn split_song_title(song: &str) -> Option<(&str, &str)> {
        let start = song.find(['"', '\''])?;
        let (quote, rest) = song[start..].split_at(1);

        // Metadata that can follow the closing quote of a title: none at
        // all, an episode annotation, or an artist credit.
        let followed_by_metadata = |metadata: &str| {
            metadata.is_empty()
                || metadata.starts_with("(ep")
                || metadata
                    .strip_prefix("by")
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        };

        // With an odd number of delimiters the last one cannot pair with a
        // quoted artist credit, so it closes the title (an apostrophe inside
        // a title reads as this case) — but only when real metadata follows.
        if song[start..].matches(quote).count() % 2 == 1
            && let Some((title, metadata)) = rest.rsplit_once(quote)
            && followed_by_metadata(metadata.trim_start())
        {
            return Some((title, metadata));
        }

        // Otherwise a quote inside the title or artist name can mimic the
        // closing quote, so only a quote directly followed by an artist
        // credit wins: an empty or "(ep…" suffix also follows the artist's
        // own closing quote in `"Song" by "Artist"`-shaped text and would
        // let that quote swallow the title.
        rest.rmatch_indices(quote)
            .map(|(end, quote)| (&rest[..end], rest[end + quote.len()..].trim_start()))
            .find(|(_, metadata)| {
                metadata
                    .strip_prefix("by")
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            })
            .or_else(|| rest.rsplit_once(quote))
    }

    #[instrument(name = "mal_response.get_artist_names", skip(metadata))]
    fn get_artist_names(metadata: &str) -> Option<String> {
        let artists = metadata
            .trim_start()
            .strip_prefix("by")?
            .strip_prefix(char::is_whitespace)?;
        let artist_names = artists
            .rsplit_once("(ep")
            .map_or(artists, |(names, _)| names)
            .trim();
        if artist_names.is_empty() {
            return None;
        }

        if artist_names.split('&').count() > 3 {
            let mut artist_names = artist_names.split('&').take(3).collect::<Vec<&str>>();
            artist_names.push("and more");
            Some(artist_names.join(", "))
        } else {
            Some(artist_names.to_string())
        }
    }

    #[instrument(name = "mal_response.get_episode_numbers", skip(song))]
    fn get_episode_numbers(song: &str) -> Option<String> {
        let start_index = song.rfind("(ep")?;
        let annotation = &song[(start_index + 1)..];
        let end_index = annotation.find(')')?;
        Some(annotation[..end_index].to_string())
    }

    #[instrument(name = "mal_response.get_song_number", skip(song))]
    fn get_song_number(song: &str) -> Option<u32> {
        let (number, _) = song.trim_start().strip_prefix('#')?.split_once(':')?;
        number.parse().ok()
    }

    pub fn transform_mal_link(&self) -> String {
        let link = format!("https://www.myanimelist.net/anime/{}", self.id);
        linker("MyAnimeList", &link)
    }

    pub fn transform_thumbnail(&self) -> Option<String> {
        self.main_picture
            .large
            .clone()
            .or_else(|| self.main_picture.medium.clone())
    }

    pub fn transform_title(&self) -> String {
        self.title.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{MalResponse, ParsedSong};

    #[test]
    fn theme_lists_keep_valid_songs_when_delimiters_are_malformed() {
        let cases = [
            (r#""Baby君" by Artist"#, "2. Baby君 by Artist"),
            ("\"", "2. No information available"),
            (r#""Song" by"#, "2. Song"),
            (r#""Title )foo(" by Artist"#, "2. Title )foo( by Artist"),
            (r#": #8 "Song" by Artist"#, "2. Song by Artist"),
            (
                "'Gettin' by on Love' by L'Arc-en-Ciel",
                "2. Gettin' by on Love by L'Arc-en-Ciel",
            ),
            (
                "'Gettin' by on Love' (eps 2-4)",
                "2. Gettin' by on Love · eps 2-4",
            ),
            ("'Gettin' by on Love'", "2. Gettin' by on Love"),
            (r#""Song" by "Artist""#, "2. Song by \"Artist\""),
            (
                r#""Song" by "Artist" (eps 1-2)"#,
                "2. Song by \"Artist\" · eps 1-2",
            ),
        ];

        for (input, expected) in cases {
            let themes = [
                r#"#7: "Stand by Me (スタンド・バイ・ミー)" by Ben E. King (eps 2-4)"#,
                input,
                "#9: 'Again' by YUI",
            ]
            .map(|text| serde_json::json!({ "id": 1, "anime_id": 5114, "text": text }));
            let response: MalResponse = serde_json::from_value(serde_json::json!({
                "id": 5114,
                "title": "Fullmetal Alchemist: Brotherhood",
                "opening_themes": themes,
                "ending_themes": themes,
            }))
            .expect("MAL response should deserialize");

            for parse in [MalResponse::parse_openings, MalResponse::parse_endings] {
                let songs = parse(&response);
                assert_eq!(
                    MalResponse::format_parsed_songs(&songs),
                    format!(
                        "7. Stand by Me (スタンド・バイ・ミー) by Ben E. King · eps 2-4\n{expected}\n9. Again by YUI"
                    ),
                    "input: {input:?}"
                );
                assert_eq!(songs[0].romaji_name, "Stand by Me ");
                assert_eq!(songs[0].kana_name.as_deref(), Some("スタンド・バイ・ミー"));
                assert_eq!(songs[1].kana_name, None);
            }
        }
    }

    #[test]
    fn unclosed_kana_annotation_keeps_romaji_search_title() {
        let response: MalResponse = serde_json::from_value(serde_json::json!({
            "id": 5114,
            "title": "Fullmetal Alchemist: Brotherhood",
            "opening_themes": [
                { "id": 1, "anime_id": 5114, "text": r#"#1: "Again (アゲイン" by YUI"# }
            ],
            "ending_themes": [],
        }))
        .expect("MAL response should deserialize");

        let songs = MalResponse::parse_openings(&response);
        assert_eq!(songs[0].song_name, "Again (アゲイン");
        assert_eq!(songs[0].romaji_name, "Again ");
        assert_eq!(songs[0].kana_name, None);
        assert_eq!(songs[0].artist_names.as_deref(), Some("YUI"));
    }

    #[test]
    fn apostrophe_title_without_artist_keeps_full_title() {
        let cases = [
            ("'Gettin' by on Love'", "Gettin' by on Love", None, None),
            (
                "'Gettin' by on Love' (eps 2-4)",
                "Gettin' by on Love",
                None,
                Some("eps 2-4"),
            ),
            (
                "'Gettin' by on Love' by L'Arc-en-Ciel",
                "Gettin' by on Love",
                Some("L'Arc-en-Ciel"),
                None,
            ),
        ];

        for (text, expected_title, expected_artist, expected_episodes) in cases {
            let response: MalResponse = serde_json::from_value(serde_json::json!({
                "id": 5114,
                "title": "Fullmetal Alchemist: Brotherhood",
                "opening_themes": [{ "id": 1, "anime_id": 5114, "text": text }],
                "ending_themes": [{ "id": 2, "anime_id": 5114, "text": text }],
            }))
            .expect("MAL response should deserialize");

            for parse in [MalResponse::parse_openings, MalResponse::parse_endings] {
                let songs = parse(&response);
                assert_eq!(songs[0].song_name, expected_title, "text: {text}");
                assert_eq!(songs[0].romaji_name, expected_title, "text: {text}");
                assert_eq!(songs[0].kana_name, None, "text: {text}");
                assert_eq!(
                    songs[0].artist_names.as_deref(),
                    expected_artist,
                    "text: {text}"
                );
                assert_eq!(
                    songs[0].episode_numbers.as_deref(),
                    expected_episodes,
                    "text: {text}"
                );
            }
        }
    }

    #[test]
    fn get_song_number_parses_numeric_prefixes() {
        let song = "#1: \"Again\" by YUI";

        assert_eq!(MalResponse::get_song_number(song), Some(1));
    }

    #[test]
    fn get_song_number_ignores_non_numeric_prefixes() {
        let song = "#TV: \"Again\" by YUI";

        assert_eq!(MalResponse::get_song_number(song), None);
    }

    #[test]
    fn format_parsed_songs_uses_friendly_empty_state() {
        assert_eq!(
            MalResponse::format_parsed_songs(&[]),
            "No theme songs listed yet."
        );
    }

    #[test]
    fn format_parsed_songs_uses_episode_label() {
        let songs = vec![ParsedSong {
            display_number: 1,
            song_name: "Again".to_string(),
            romaji_name: "Again".to_string(),
            kana_name: None,
            artist_names: Some("YUI".to_string()),
            episode_numbers: Some("eps 1-14".to_string()),
            spotify_url: None,
        }];

        assert_eq!(
            MalResponse::format_parsed_songs(&songs),
            "1. Again by YUI · eps 1-14"
        );
    }

    #[test]
    fn get_episode_numbers_extracts_annotation() {
        let song = "#1: \"Again\" by YUI (eps 1-14)";

        assert_eq!(
            MalResponse::get_episode_numbers(song),
            Some("eps 1-14".to_string())
        );
    }

    #[test]
    fn get_episode_numbers_ignores_unclosed_annotation() {
        let song = "#1: \"Again\" by YUI (eps 1-14";

        assert_eq!(MalResponse::get_episode_numbers(song), None);
    }

    #[test]
    fn get_episode_numbers_ignores_songs_without_annotation() {
        let song = "#1: \"Again\" by YUI";

        assert_eq!(MalResponse::get_episode_numbers(song), None);
    }

    #[test]
    fn transform_thumbnail_prefers_large_image() {
        let response = response_with_pictures(
            Some("https://example.com/medium.jpg"),
            Some("https://example.com/large.jpg"),
        );

        assert_eq!(
            response.transform_thumbnail(),
            Some("https://example.com/large.jpg".to_string())
        );
    }

    #[test]
    fn transform_thumbnail_falls_back_to_medium_image() {
        let response = response_with_pictures(Some("https://example.com/medium.jpg"), None);

        assert_eq!(
            response.transform_thumbnail(),
            Some("https://example.com/medium.jpg".to_string())
        );
    }

    #[test]
    fn transform_thumbnail_handles_missing_images() {
        let response = response_with_pictures(None, None);

        assert_eq!(response.transform_thumbnail(), None);
    }

    #[test]
    fn transform_thumbnail_handles_missing_main_picture() {
        let response: MalResponse = serde_json::from_value(serde_json::json!({
            "id": 5114,
            "title": "Fullmetal Alchemist: Brotherhood",
            "opening_themes": [],
            "ending_themes": []
        }))
        .expect("MAL response should deserialize");

        assert_eq!(response.transform_thumbnail(), None);
    }

    fn response_with_pictures(medium: Option<&str>, large: Option<&str>) -> MalResponse {
        serde_json::from_value(serde_json::json!({
            "id": 5114,
            "title": "Fullmetal Alchemist: Brotherhood",
            "main_picture": {
                "medium": medium,
                "large": large
            },
            "opening_themes": [],
            "ending_themes": []
        }))
        .expect("MAL response should deserialize")
    }

    #[test]
    fn transform_mal_link_returns_source_link() {
        let response: MalResponse = serde_json::from_value(serde_json::json!({
            "id": 5114,
            "title": "Fullmetal Alchemist: Brotherhood",
            "main_picture": {
                "medium": "https://example.com/medium.jpg",
                "large": "https://example.com/large.jpg"
            },
            "opening_themes": [],
            "ending_themes": []
        }))
        .expect("MAL response should deserialize");

        assert_eq!(
            response.transform_mal_link(),
            "[MyAnimeList](https://www.myanimelist.net/anime/5114)"
        );
    }
}
