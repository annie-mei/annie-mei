use crate::utils::formatter::{bold, linker};

use std::{collections::HashSet, fmt::Write};

use serde::Deserialize;
use tracing::instrument;

const MAX_SONGS_PER_SECTION: usize = 10;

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
                songs_list.truncate(MAX_SONGS_PER_SECTION);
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

    #[instrument(skip_all)]
    pub fn format_song_sections(
        &self,
        openings: &[ParsedSong],
        endings: &[ParsedSong],
    ) -> (String, String) {
        let exceeds_song_limit = |original: &Option<Vec<SongInfo>>| {
            original
                .as_ref()
                .is_some_and(|songs| songs.len() > MAX_SONGS_PER_SECTION)
        };
        (
            Self::format_parsed_songs(openings, exceeds_song_limit(&self.opening_themes)),
            Self::format_parsed_songs(endings, exceeds_song_limit(&self.ending_themes)),
        )
    }

    /// Format a slice of [`ParsedSong`] values into the Discord display string.
    /// Keep whole song rows (including Spotify links) within Discord's field limit.
    #[instrument(name = "mal_response.format_parsed_songs", skip(songs))]
    fn format_parsed_songs(songs: &[ParsedSong], omitted_by_count: bool) -> String {
        const FIELD_LIMIT: usize = 1024;
        const OMITTED: &str = "… Some theme songs omitted.";

        if songs.is_empty() {
            return "No theme songs listed yet.".to_string();
        }

        let mut lines: Vec<String> = Vec::with_capacity(songs.len());
        // Count a separator after each row so the same length includes the
        // newline before the notice if any rows are dropped.
        let mut length = 0;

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

            length += line.chars().count() + 1;
            lines.push(line);
        }

        if omitted_by_count || length > FIELD_LIMIT + 1 {
            let row_budget = FIELD_LIMIT - OMITTED.chars().count();
            while length > row_budget
                && let Some(line) = lines.pop()
            {
                length -= line.chars().count() + 1;
            }
            lines.push(OMITTED.to_string());
        }

        lines.join("\n")
    }

    #[instrument(name = "mal_response.split_song_title", skip(song))]
    fn split_song_title(song: &str) -> Option<(&str, &str)> {
        let start = song.find(['"', '\''])?;
        let (quote, rest) = song[start..].split_at(1);
        let quote_char = quote.chars().next()?;

        // A closed episode annotation at the very end of the credit,
        // ignoring trailing whitespace.
        let ends_with_annotation =
            |text: &str| text.starts_with("(ep") && text.trim_end().ends_with(')');

        // The artist of a complete credit runs from "by" to the end of the
        // text (before any trailing episode annotation). If it ends with the
        // title's quote delimiter, that trailing quote must close a non-empty
        // quoted performer inside the credit (such as `"Artist"` or
        // `Other & "Artist"`), rather than being the title's own closing quote
        // (such as `on Love'`, `and movin' on'`, or `"Love" Alone'`).
        let complete_credit = |metadata: &str| -> bool {
            let Some(after_by) = metadata.strip_prefix("by") else {
                return false;
            };
            let Some(raw_artist) = after_by.strip_prefix(char::is_whitespace) else {
                return false;
            };
            let artist = match raw_artist.rfind("(ep") {
                Some(index) if ends_with_annotation(&raw_artist[index..]) => &raw_artist[..index],
                _ => raw_artist,
            }
            .trim();
            if artist.is_empty() {
                return false;
            }
            !artist.ends_with(quote_char) || Self::ends_with_closed_quote(artist, quote_char)
        };

        // The title's closing quote is the rightmost one followed by a
        // complete credit or, when no credit parses, the rightmost one
        // followed by nothing or a trailing annotation. A quote followed by a
        // credit wins over a bare end because the artist's own closing quote
        // always sits to the right of the title's.
        let mut bare_end = None;
        let mut credit_end = None;
        for (end, _) in rest.rmatch_indices(quote) {
            let metadata = rest[end + quote.len()..].trim_start();
            if complete_credit(metadata) {
                credit_end = Some(end);
                break;
            }
            if bare_end.is_none() && (metadata.is_empty() || ends_with_annotation(metadata)) {
                bare_end = Some(end);
            }
        }

        credit_end
            .or(bare_end)
            .map(|end| (&rest[..end], &rest[end + quote.len()..]))
            .or_else(|| rest.rsplit_once(quote))
    }

    #[instrument(name = "mal_response.ends_with_closed_quote", skip(text))]
    fn ends_with_closed_quote(text: &str, quote: char) -> bool {
        let mut open_index: Option<usize> = None;
        let mut prev: Option<char> = None;
        let mut chars = text.char_indices().peekable();

        while let Some((index, ch)) = chars.next() {
            let next = chars.peek().map(|&(_, next_ch)| next_ch);
            if ch == quote {
                if let Some(open) = open_index {
                    let rest_trimmed = text[index + quote.len_utf8()..].trim_start();
                    // Single-quoted performer names can contain internal or
                    // possessive apostrophes (such as `'Art'ist'` or
                    // `'Girls' Generation'`), so only close a single-quoted
                    // span at the end of the credit or before a separator.
                    let closes_span = match quote {
                        '\'' => {
                            rest_trimmed.is_empty() || rest_trimmed.starts_with(['&', ',', '\''])
                        }
                        _ => true,
                    };
                    if closes_span {
                        let closed_non_empty = index > open + quote.len_utf8();
                        open_index = None;
                        if next.is_none() {
                            return closed_non_empty;
                        }
                    }
                } else if !prev.is_some_and(char::is_alphanumeric)
                    && next.is_some_and(|c| !c.is_whitespace() && c != quote)
                {
                    open_index = Some(index);
                }
            }
            prev = Some(ch);
        }

        false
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
            (
                r#""Baby君" by Artist"#,
                "2. Baby君 by Artist",
                "Baby君",
                "Baby君",
                Some("Artist"),
                None,
            ),
            (
                "\"",
                "2. No information available",
                "No information available",
                "No information available",
                None,
                None,
            ),
            (r#""Song" by"#, "2. Song", "Song", "Song", None, None),
            (
                r#""Title )foo(" by Artist"#,
                "2. Title )foo( by Artist",
                "Title )foo(",
                "Title )foo",
                Some("Artist"),
                None,
            ),
            (
                r#": #8 "Song" by Artist"#,
                "2. Song by Artist",
                "Song",
                "Song",
                Some("Artist"),
                None,
            ),
            (
                "'Gettin' by on Love' by L'Arc-en-Ciel",
                "2. Gettin' by on Love by L'Arc-en-Ciel",
                "Gettin' by on Love",
                "Gettin' by on Love",
                Some("L'Arc-en-Ciel"),
                None,
            ),
            (
                "'Gettin' by on Love' (eps 2-4)",
                "2. Gettin' by on Love · eps 2-4",
                "Gettin' by on Love",
                "Gettin' by on Love",
                None,
                Some("eps 2-4"),
            ),
            (
                "'Gettin' by on Love'",
                "2. Gettin' by on Love",
                "Gettin' by on Love",
                "Gettin' by on Love",
                None,
                None,
            ),
            (
                r#"'Gettin' by "Love" Alone'"#,
                r#"2. Gettin' by "Love" Alone"#,
                r#"Gettin' by "Love" Alone"#,
                r#"Gettin' by "Love" Alone"#,
                None,
                None,
            ),
            (
                r#"'Gettin' by "Love" Alone' (eps 2-4)"#,
                r#"2. Gettin' by "Love" Alone · eps 2-4"#,
                r#"Gettin' by "Love" Alone"#,
                r#"Gettin' by "Love" Alone"#,
                None,
                Some("eps 2-4"),
            ),
            (
                r#"'Gettin' by "Love" Alone' by Other & 'Artist'"#,
                r#"2. Gettin' by "Love" Alone by Other & 'Artist'"#,
                r#"Gettin' by "Love" Alone"#,
                r#"Gettin' by "Love" Alone"#,
                Some("Other & 'Artist'"),
                None,
            ),
            (
                r#""Song" by "Artist""#,
                r#"2. Song by "Artist""#,
                "Song",
                "Song",
                Some(r#""Artist""#),
                None,
            ),
            (
                r#""Song" by "Artist" (eps 1-2)"#,
                r#"2. Song by "Artist" · eps 1-2"#,
                "Song",
                "Song",
                Some(r#""Artist""#),
                Some("eps 1-2"),
            ),
            (
                r#""Song" by Other & "Artist""#,
                r#"2. Song by Other & "Artist""#,
                "Song",
                "Song",
                Some(r#"Other & "Artist""#),
                None,
            ),
            (
                r#""Song" by Other & "Artist" (eps 1-2)"#,
                r#"2. Song by Other & "Artist" · eps 1-2"#,
                "Song",
                "Song",
                Some(r#"Other & "Artist""#),
                Some("eps 1-2"),
            ),
            (
                "'Song' by 'Girls' Generation'",
                "2. Song by 'Girls' Generation'",
                "Song",
                "Song",
                Some("'Girls' Generation'"),
                None,
            ),
            (
                "'Song' by 'Girls' Generation' (eps 1-2)",
                "2. Song by 'Girls' Generation' · eps 1-2",
                "Song",
                "Song",
                Some("'Girls' Generation'"),
                Some("eps 1-2"),
            ),
        ];

        for (
            input,
            expected,
            expected_title,
            expected_romaji,
            expected_artist,
            expected_episodes,
        ) in cases
        {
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
                assert_eq!(songs.len(), 3, "input: {input:?}");
                assert_eq!(
                    MalResponse::format_parsed_songs(&songs, false),
                    format!(
                        "7. Stand by Me (スタンド・バイ・ミー) by Ben E. King · eps 2-4\n{expected}\n9. Again by YUI"
                    ),
                    "input: {input:?}"
                );
                assert_eq!(songs[0].display_number, 7, "input: {input:?}");
                assert_eq!(
                    songs[0].song_name, "Stand by Me (スタンド・バイ・ミー)",
                    "input: {input:?}"
                );
                assert_eq!(songs[0].romaji_name, "Stand by Me ", "input: {input:?}");
                assert_eq!(
                    songs[0].kana_name.as_deref(),
                    Some("スタンド・バイ・ミー"),
                    "input: {input:?}"
                );
                assert_eq!(
                    songs[0].artist_names.as_deref(),
                    Some("Ben E. King"),
                    "input: {input:?}"
                );
                assert_eq!(
                    songs[0].episode_numbers.as_deref(),
                    Some("eps 2-4"),
                    "input: {input:?}"
                );

                assert_eq!(songs[1].display_number, 2, "input: {input:?}");
                assert_eq!(songs[1].song_name, expected_title, "input: {input:?}");
                assert_eq!(songs[1].romaji_name, expected_romaji, "input: {input:?}");
                assert_eq!(songs[1].kana_name, None, "input: {input:?}");
                assert_eq!(
                    songs[1].artist_names.as_deref(),
                    expected_artist,
                    "input: {input:?}"
                );
                assert_eq!(
                    songs[1].episode_numbers.as_deref(),
                    expected_episodes,
                    "input: {input:?}"
                );

                assert_eq!(songs[2].display_number, 9, "input: {input:?}");
                assert_eq!(songs[2].song_name, "Again", "input: {input:?}");
                assert_eq!(songs[2].romaji_name, "Again", "input: {input:?}");
                assert_eq!(songs[2].kana_name, None, "input: {input:?}");
                assert_eq!(
                    songs[2].artist_names.as_deref(),
                    Some("YUI"),
                    "input: {input:?}"
                );
                assert_eq!(songs[2].episode_numbers, None, "input: {input:?}");
            }
        }
    }

    #[test]
    fn quoted_credits_keep_title_and_artist_across_delimiter_combinations() {
        let titles = [
            (r#""Song""#, "Song"),
            ("'Song'", "Song"),
            (r#""It's a Song""#, "It's a Song"),
            ("'It's a Song'", "It's a Song"),
            (r#"'Gettin' by "Love" Alone'"#, r#"Gettin' by "Love" Alone"#),
        ];
        let artists = [
            "Artist",
            "L'Arc-en-Ciel",
            r#""Artist""#,
            "'Artist'",
            "'Art'ist'",
            "'Girls' Generation'",
            "'Guns N' Roses'",
            r#""Artist" & Other"#,
            "'Artist' & Other",
            "'Girls' Generation' & Other",
            r#"Other & "Artist""#,
            "Other & 'Artist'",
            "Other & 'Art'ist'",
            "Other & 'Girls' Generation'",
            "Other & 'Guns N' Roses'",
            "L'Arc-en-Ciel & 'Artist'",
            "L'Arc-en-Ciel & 'Girls' Generation'",
            r#""Artist" & "Other""#,
            "'Artist' & 'Other'",
            "'Girls' Generation' & 'Artist'",
        ];

        for (title, expected_title) in titles {
            for artist in artists {
                for (suffix, expected_episodes) in [
                    ("", None),
                    (" (eps 1-2)", Some("eps 1-2")),
                    (" ", None),
                    (" (eps 1-2) ", Some("eps 1-2")),
                ] {
                    let text = format!("#2: {title} by {artist}{suffix}");
                    let response: MalResponse = serde_json::from_value(serde_json::json!({
                        "id": 5114,
                        "title": "Fullmetal Alchemist: Brotherhood",
                        "opening_themes": [{ "id": 1, "anime_id": 5114, "text": text }],
                        "ending_themes": [{ "id": 2, "anime_id": 5114, "text": text }],
                    }))
                    .expect("MAL response should deserialize");

                    for parse in [MalResponse::parse_openings, MalResponse::parse_endings] {
                        let songs = parse(&response);
                        assert_eq!(songs.len(), 1, "input: {text}");
                        assert_eq!(songs[0].display_number, 2, "input: {text}");
                        assert_eq!(songs[0].song_name, expected_title, "input: {text}");
                        assert_eq!(songs[0].romaji_name, expected_title, "input: {text}");
                        assert_eq!(songs[0].kana_name, None, "input: {text}");
                        assert_eq!(
                            songs[0].artist_names.as_deref(),
                            Some(artist),
                            "input: {text}"
                        );
                        assert_eq!(
                            songs[0].episode_numbers.as_deref(),
                            expected_episodes,
                            "input: {text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn unclosed_kana_annotation_keeps_romaji_search_title() {
        let theme = serde_json::json!({
            "id": 1,
            "anime_id": 5114,
            "text": r#"#1: "Again (アゲイン" by YUI"#
        });
        let response: MalResponse = serde_json::from_value(serde_json::json!({
            "id": 5114,
            "title": "Fullmetal Alchemist: Brotherhood",
            "opening_themes": [theme],
            "ending_themes": [theme],
        }))
        .expect("MAL response should deserialize");

        for parse in [MalResponse::parse_openings, MalResponse::parse_endings] {
            let songs = parse(&response);
            assert_eq!(songs.len(), 1);
            assert_eq!(songs[0].display_number, 1);
            assert_eq!(songs[0].song_name, "Again (アゲイン");
            assert_eq!(songs[0].romaji_name, "Again ");
            assert_eq!(songs[0].kana_name, None);
            assert_eq!(songs[0].artist_names.as_deref(), Some("YUI"));
            assert_eq!(songs[0].episode_numbers, None);
        }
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
            (
                "'Gettin' by and movin' on'",
                "Gettin' by and movin' on",
                None,
                None,
            ),
            (
                "'Gettin' by and movin' on' (eps 2-4)",
                "Gettin' by and movin' on",
                None,
                Some("eps 2-4"),
            ),
            (
                r#"'Gettin' by "Love" Alone'"#,
                r#"Gettin' by "Love" Alone"#,
                None,
                None,
            ),
            (
                r#"'Gettin' by "Love" Alone' (eps 2-4)"#,
                r#"Gettin' by "Love" Alone"#,
                None,
                Some("eps 2-4"),
            ),
            (
                r#"'Gettin' by "Love" Alone' (eps 2-4) "#,
                r#"Gettin' by "Love" Alone"#,
                None,
                Some("eps 2-4"),
            ),
            (r#"'Gettin' by "Love"'"#, r#"Gettin' by "Love""#, None, None),
            (
                r#"'Gettin' by "Love"' (eps 2-4)"#,
                r#"Gettin' by "Love""#,
                None,
                Some("eps 2-4"),
            ),
            ("'Gettin' by 'A' & B'", "Gettin' by 'A' & B", None, None),
            (
                "'Gettin' by 'A' & B' (eps 2-4)",
                "Gettin' by 'A' & B",
                None,
                Some("eps 2-4"),
            ),
            ("'Gettin' by 'Love''", "Gettin' by 'Love'", None, None),
            (
                "'Gettin' by 'Love'' (eps 2-4)",
                "Gettin' by 'Love'",
                None,
                Some("eps 2-4"),
            ),
            (
                r#""Gettin" by 'Love' Alone""#,
                r#"Gettin" by 'Love' Alone"#,
                None,
                None,
            ),
            (
                r#""Gettin" by 'Love' Alone" (eps 2-4)"#,
                r#"Gettin" by 'Love' Alone"#,
                None,
                Some("eps 2-4"),
            ),
            (
                r#""Gettin" by "Love" Alone""#,
                r#"Gettin" by "Love" Alone"#,
                None,
                None,
            ),
            (
                r#""Gettin" by "Love" Alone" (eps 2-4)"#,
                r#"Gettin" by "Love" Alone"#,
                None,
                Some("eps 2-4"),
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
                assert_eq!(songs.len(), 1, "text: {text}");
                assert_eq!(songs[0].display_number, 1, "text: {text}");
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
            MalResponse::format_parsed_songs(&[], false),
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
            MalResponse::format_parsed_songs(&songs, false),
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
