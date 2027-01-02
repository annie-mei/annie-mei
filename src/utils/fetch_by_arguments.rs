use crate::{
    commands::latency,
    utils::requests::anilist::{AniListClient, AniListRequestError},
};

use serde_json::json;
use tracing::{info, instrument, warn};
use wana_kana::{ConvertJapanese, IsJapaneseStr};

/// Japanese particles reliable enough to split on in title searches.
/// Only the hiragana/katakana forms of `no` are used — they are almost always
/// true particles in compound titles, whereas single-kana particles like は,
/// と, で frequently appear inside words (e.g. はたらく, とじまり, です).
const KANA_PARTICLES: &[&str] = &["の", "ノ"];

/// Splits kana text at particle boundaries and transliterates each segment,
/// producing spaced romaji that AniList can match
/// (e.g. `きめつのやいば` → `kimetsu no yaiba`).
///
/// Only splits at particles that are both preceded and followed by at least one
/// other character, so leading/trailing particles are kept attached.
#[instrument(name = "kana.particle_spaced_romaji", fields(input_len = input.len()))]
fn kana_to_particle_spaced_romaji(input: &str) -> String {
    let mut split_positions: Vec<(usize, usize)> = Vec::new();

    for particle in KANA_PARTICLES {
        let particle_len = particle.len();
        let mut search_from = 0;
        while let Some(pos) = input[search_from..].find(particle) {
            let abs_pos = search_from + pos;
            if abs_pos > 0 && abs_pos + particle_len < input.len() {
                split_positions.push((abs_pos, abs_pos + particle_len));
            }
            search_from = abs_pos + particle_len;
        }
    }

    if split_positions.is_empty() {
        return input.to_romaji();
    }

    split_positions.sort_by_key(|&(start, _)| start);
    split_positions.dedup();

    let mut segments: Vec<&str> = Vec::new();
    let mut prev_end = 0;
    for &(start, end) in &split_positions {
        if start < prev_end {
            continue;
        }
        if start > prev_end {
            segments.push(&input[prev_end..start]);
        }
        segments.push(&input[start..end]);
        prev_end = end;
    }
    if prev_end < input.len() {
        segments.push(&input[prev_end..]);
    }

    segments
        .iter()
        .map(|s| s.to_romaji())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses an AniList GraphQL response when it is valid JSON without GraphQL
/// errors. Returns `None` on invalid JSON or non-empty `errors`.
#[instrument(name = "anilist.parse_error_free_response", skip(response))]
fn parse_error_free_response(response: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(response).ok()?;

    if value
        .get("errors")
        .and_then(|e| e.as_array())
        .is_some_and(|a| !a.is_empty())
    {
        warn!("AniList response contains GraphQL errors");
        return None;
    }

    Some(value)
}

#[instrument(name = "anilist.has_page_results", skip(response))]
fn has_page_results(response: &str, array_field: &str) -> Option<bool> {
    let value = parse_error_free_response(response)?;

    Some(
        value
            .get("data")
            .and_then(|d| d.get("Page"))
            .and_then(|p| p.get(array_field))
            .and_then(|items| items.as_array())
            .is_some_and(|a| a.iter().any(|item| !item.is_null())),
    )
}

/// Checks whether an AniList Page response contains at least one media entry.
///
/// Returns `None` when the response carries a GraphQL-level error (so the
/// caller can short-circuit instead of retrying with a different search term).
/// Returns `Some(true)` when media results exist, `Some(false)` when the
/// response is valid but empty.
#[instrument(name = "anilist.has_media_results", skip(response))]
fn has_media_results(response: &str) -> Option<bool> {
    has_page_results(response, "media")
}

/// Checks whether an AniList Page response contains at least one character entry.
#[instrument(name = "anilist.has_character_results", skip(response))]
fn has_character_results(response: &str) -> Option<bool> {
    has_page_results(response, "characters")
}

/// Returns true only when an AniList media search payload is error-free and
/// contains at least one item in `data.Page.media` matching the requested
/// `media_type` (case-insensitively).
#[instrument(
    name = "anilist.is_cacheable_media_search_response",
    skip(response),
    fields(media_type = ?media_type)
)]
pub fn is_cacheable_media_search_response(
    response: &str,
    media_type: crate::models::media_type::MediaType,
) -> bool {
    let Some(value) = parse_error_free_response(response) else {
        return false;
    };

    let expected_type = match media_type {
        crate::models::media_type::MediaType::Anime => "anime",
        crate::models::media_type::MediaType::Manga => "manga",
    };

    value
        .get("data")
        .and_then(|d| d.get("Page"))
        .and_then(|p| p.get("media"))
        .and_then(|items| items.as_array())
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| t.eq_ignore_ascii_case(expected_type))
            })
        })
}

/// Returns true only when an AniList character search payload is error-free and
/// contains at least one item in `data.Page.characters`.
#[instrument(
    name = "anilist.is_cacheable_character_search_response",
    skip(response)
)]
pub fn is_cacheable_character_search_response(response: &str) -> bool {
    has_character_results(response) == Some(true)
}

#[instrument(
    name = "anilist.fetch_name_search",
    skip(client, query),
    fields(search_len = search.len())
)]
async fn fetch_name_search(
    client: &AniListClient,
    query: &str,
    search: &str,
) -> Result<(String, Option<bool>), AniListRequestError> {
    let json = json!({"query": query, "variables": {"search": search}});
    let result = client.send_request(json).await?;
    let has_results = has_media_results(&result);

    Ok((result, has_results))
}

#[instrument(name = "anilist.fetch_by_id", skip(client, query), fields(id = id))]
pub async fn fetch_by_id(
    client: &AniListClient,
    query: String,
    id: u32,
) -> Result<String, AniListRequestError> {
    let json = json!({"query": query, "variables": {"id":id}});
    let result = client.send_request(json).await?;
    info!("Fetched By ID: {:#?}", id);
    Ok(result)
}

#[instrument(skip(client, query, name), fields(name_len = name.len()))]
pub async fn fetch_by_name(
    client: &AniListClient,
    query: String,
    name: String,
) -> Result<String, AniListRequestError> {
    fetch_by_name_with_degradation(client, query, name)
        .await
        .map(|(body, _)| body)
}

/// The second value marks a native fallback served after a failed romaji lookup.
/// Callers may use its results, but must not cache them as the preferred match.
#[instrument(name = "anilist.fetch_by_name", skip(client, query, name), fields(name_len = name.len()))]
pub(crate) async fn fetch_by_name_with_degradation(
    client: &AniListClient,
    query: String,
    name: String,
) -> Result<(String, bool), AniListRequestError> {
    if !name.as_str().is_japanese() {
        let (result, _) = fetch_name_search(client, &query, &name).await?;
        info!("Fetched By Name: {:#?}", name);
        return Ok((result, false));
    }

    // Try the original Japanese input, but only keep it as a fallback. Short kana
    // abbreviations can return weak partial native-title matches, while AniList
    // often has a stronger romaji synonym/search match (e.g. このすば → konosuba).
    let (mut fallback, kana_has_results) = fetch_name_search(client, &query, &name).await?;
    let Some(has_native_candidates) = kana_has_results else {
        return Ok((fallback, false));
    };

    // Keep the existing preference order: spaced romaji, compact romaji, then native.
    let spaced = kana_to_particle_spaced_romaji(&name);
    let compact = name.to_romaji();
    let lookups = [
        ("spaced_romaji", spaced.as_str()),
        ("compact_romaji", compact.as_str()),
    ];
    for (strategy, term) in lookups.into_iter().skip(usize::from(spaced == compact)) {
        match fetch_name_search(client, &query, term).await {
            Ok((body, Some(true))) => {
                info!(strategy, "Fetched By Name: {term:#?}");
                return Ok((body, false));
            }
            Ok((body, Some(false))) => {
                if !has_native_candidates {
                    fallback = body;
                }
            }
            failure if has_native_candidates => {
                let (reason, http_status) = match failure {
                    Err(AniListRequestError::NonSuccessStatus { status, .. }) => {
                        ("http_status", Some(status))
                    }
                    Err(_) => ("transport", None),
                    Ok(_) => ("invalid_graphql_response", None),
                };
                warn!(
                    strategy,
                    reason,
                    ?http_status,
                    "Romaji lookup failed; serving uncached native AniList results"
                );
                latency::used_fallback();
                return Ok((fallback, true));
            }
            failure => return failure.map(|(body, _)| (body, false)),
        }
    }
    if has_native_candidates {
        info!(strategy = "japanese_fallback", "Fetched By Name: {name:#?}");
    }
    Ok((fallback, false))
}

#[instrument(name = "anilist.fetch_by_raw_name", skip(client, query), fields(name_len = name.len()))]
pub async fn fetch_by_raw_name(
    client: &AniListClient,
    query: String,
    name: String,
) -> Result<String, AniListRequestError> {
    let json = json!({"query": query, "variables": {"search": name}});
    let result = client.send_request(json).await?;
    info!("Fetched By Raw Name");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::{Method::POST, MockServer};
    use std::time::Duration;

    const NATIVE: &str = "きめつのやいば";
    const SPACED: &str = "kimetsu no yaiba";
    const COMPACT: &str = "kimetsunoyaiba";
    const NATIVE_RESULT: &str = r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}"#;
    const ROMAJI_RESULT: &str = r#"{"data":{"Page":{"media":[{"id":2,"type":"ANIME"}]}}}"#;
    const EMPTY: &str = r#"{"data":{"Page":{"media":[null]}}}"#;
    const GRAPHQL_ERROR: &str = r#"{"data":null,"errors":[{"message":"unavailable"}]}"#;

    #[instrument(skip(steps))]
    async fn mock_search(
        name: &str,
        steps: &[(&str, u16, &str, Duration)],
    ) -> Result<(String, bool), AniListRequestError> {
        let server = MockServer::start_async().await;
        let client = AniListClient::new(
            server.base_url().parse().expect("mock URL"),
            Duration::from_secs(1),
        )
        .expect("mock client");
        let mut mocks = Vec::new();
        for &(search, status, body, delay) in steps {
            mocks.push(
                server
                    .mock_async(|when, then| {
                        when.method(POST)
                            .json_body(json!({"query":"query", "variables":{"search":search}}));
                        then.status(status).body(body).delay(delay);
                    })
                    .await,
            );
        }
        let result = fetch_by_name_with_degradation(&client, "query".into(), name.into()).await;
        for mock in mocks {
            mock.assert_async().await;
        }
        result
    }

    #[tokio::test]
    #[instrument]
    async fn native_results_survive_spaced_or_compact_romaji_failure() {
        for romaji in [SPACED, COMPACT] {
            for (status, body, delay) in [
                (503, "unavailable", Duration::ZERO),
                (200, GRAPHQL_ERROR, Duration::ZERO),
                (200, ROMAJI_RESULT, Duration::from_secs(3)),
            ] {
                let mut steps = vec![(NATIVE, 200, NATIVE_RESULT, Duration::ZERO)];
                if romaji == COMPACT {
                    steps.push((SPACED, 200, EMPTY, Duration::ZERO));
                }
                steps.push((romaji, status, body, delay));
                let result = mock_search(NATIVE, &steps).await;
                assert_eq!(
                    result
                        .as_ref()
                        .map(|(body, degraded)| (body.as_str(), *degraded))
                        .map_err(ToString::to_string),
                    Ok((NATIVE_RESULT, true)),
                    "{romaji}: status={status}, delay={delay:?}"
                );
            }
        }
    }

    #[tokio::test]
    #[instrument]
    async fn clean_name_search_order_and_errors_without_native_candidates_are_unchanged() {
        for (name, steps, expected) in [
            (
                "Demon Slayer",
                vec![("Demon Slayer", 200, ROMAJI_RESULT, Duration::ZERO)],
                ROMAJI_RESULT,
            ),
            (
                NATIVE,
                vec![
                    (NATIVE, 200, NATIVE_RESULT, Duration::ZERO),
                    (SPACED, 200, ROMAJI_RESULT, Duration::ZERO),
                ],
                ROMAJI_RESULT,
            ),
            (
                NATIVE,
                vec![
                    (NATIVE, 200, NATIVE_RESULT, Duration::ZERO),
                    (SPACED, 200, EMPTY, Duration::ZERO),
                    (COMPACT, 200, ROMAJI_RESULT, Duration::ZERO),
                ],
                ROMAJI_RESULT,
            ),
            (
                NATIVE,
                vec![
                    (NATIVE, 200, NATIVE_RESULT, Duration::ZERO),
                    (SPACED, 200, EMPTY, Duration::ZERO),
                    (COMPACT, 200, EMPTY, Duration::ZERO),
                ],
                NATIVE_RESULT,
            ),
            (
                NATIVE,
                vec![
                    (NATIVE, 200, EMPTY, Duration::ZERO),
                    (SPACED, 200, GRAPHQL_ERROR, Duration::ZERO),
                ],
                GRAPHQL_ERROR,
            ),
        ] {
            let (body, degraded) = mock_search(name, &steps).await.expect("HTTP success");
            assert_eq!((body.as_str(), degraded), (expected, false));
        }
        let result = mock_search(
            NATIVE,
            &[
                (NATIVE, 200, EMPTY, Duration::ZERO),
                (SPACED, 200, EMPTY, Duration::ZERO),
                (COMPACT, 503, "unavailable", Duration::ZERO),
            ],
        )
        .await;
        assert!(matches!(
            result,
            Err(AniListRequestError::NonSuccessStatus { status: 503, .. })
        ));
    }

    #[test]
    fn spaced_romaji_splits_at_no_particle() {
        let result = kana_to_particle_spaced_romaji("きめつのやいば");
        assert_eq!(result, "kimetsu no yaiba");
    }

    #[test]
    fn spaced_romaji_splits_at_katakana_no_particle() {
        let result = kana_to_particle_spaced_romaji("キメツノヤイバ");
        assert_eq!(result, "kimetsu no yaiba");
    }

    #[test]
    fn spaced_romaji_does_not_split_non_particle_kana() {
        // は inside a word is not treated as a particle
        let result = kana_to_particle_spaced_romaji("ぼくのなまえはたなかです");
        assert_eq!(result, "boku no namaehatanakadesu");
    }

    #[test]
    fn spaced_romaji_preserves_leading_particle() {
        // はたらくさいぼう — leading は is part of the word, not a separator
        let result = kana_to_particle_spaced_romaji("はたらくさいぼう");
        assert_eq!(result, "hatarakusaibou");
    }

    #[test]
    fn spaced_romaji_preserves_leading_no_particle() {
        // Leading の is not preceded by another character, so it stays attached.
        assert_eq!(kana_to_particle_spaced_romaji("のあ"), "noa");
        assert_eq!(kana_to_particle_spaced_romaji("ノア"), "noa");
    }

    #[test]
    fn spaced_romaji_splits_consecutive_medial_no_particles() {
        // Adjacent medial の particles split individually without dropping segments.
        assert_eq!(kana_to_particle_spaced_romaji("あののか"), "a no no ka");
        assert_eq!(kana_to_particle_spaced_romaji("アノノカ"), "a no no ka");
    }

    #[test]
    fn spaced_romaji_preserves_trailing_particle() {
        let result = kana_to_particle_spaced_romaji("たなかの");
        assert_eq!(result, "tanakano");
    }

    #[test]
    fn spaced_romaji_no_particles_returns_compact() {
        let result = kana_to_particle_spaced_romaji("なると");
        assert_eq!(result, "naruto");
    }

    #[test]
    fn spaced_romaji_single_particle_between_segments() {
        // すずめのとじまり → suzume no tojimari
        let result = kana_to_particle_spaced_romaji("すずめのとじまり");
        assert_eq!(result, "suzume no tojimari");
    }

    #[test]
    fn spaced_romaji_medial_non_no_particle_not_split() {
        // おとうと contains と in a medial position but it is not a split particle
        let result = kana_to_particle_spaced_romaji("おとうと");
        assert_eq!(result, "otouto");
    }

    #[test]
    fn has_media_results_some_true_for_non_empty() {
        let json = r#"{"data":{"Page":{"media":[{"id":1}]}}}"#;
        assert_eq!(has_media_results(json), Some(true));
    }

    #[test]
    fn has_media_results_some_false_for_empty() {
        let json = r#"{"data":{"Page":{"media":[]}}}"#;
        assert_eq!(has_media_results(json), Some(false));
    }

    #[test]
    fn has_media_results_some_false_for_missing_field() {
        let json = r#"{"data":{"Page":{}}}"#;
        assert_eq!(has_media_results(json), Some(false));
    }

    #[test]
    fn has_media_results_none_for_invalid_json() {
        assert_eq!(has_media_results("not json"), None);
    }

    #[test]
    fn has_media_results_none_for_graphql_errors() {
        let json = r#"{"data":null,"errors":[{"message":"query error"}]}"#;
        assert_eq!(has_media_results(json), None);
    }

    #[test]
    #[instrument]
    fn has_character_results_distinguishes_non_empty_empty_and_errors() {
        assert_eq!(
            has_character_results(r#"{"data":{"Page":{"characters":[{"id":1}]}}}"#),
            Some(true)
        );
        assert_eq!(
            has_character_results(r#"{"data":{"Page":{"characters":[]}}}"#),
            Some(false)
        );
        assert_eq!(
            has_character_results(r#"{"data":{"Page":{"characters":null}}}"#),
            Some(false)
        );
        assert_eq!(
            has_character_results(
                r#"{"data":{"Page":{"characters":[{"id":1}]}},"errors":[{"message":"outage"}]}"#
            ),
            None
        );
        assert_eq!(has_character_results("not json"), None);
    }

    #[test]
    #[instrument]
    fn cacheable_search_helpers_reject_empty_null_and_error_payloads() {
        use crate::models::media_type::MediaType;

        assert!(is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}"#,
            MediaType::Anime
        ));
        assert!(is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[{"id":2,"type":"MANGA"}]}}}"#,
            MediaType::Manga
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[{"id":2,"type":"MANGA"}]}}}"#,
            MediaType::Anime
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}"#,
            MediaType::Manga
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[]}}}"#,
            MediaType::Anime
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":null}}}"#,
            MediaType::Anime
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[null]}}}"#,
            MediaType::Anime
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":null,"errors":[{"message":"search unavailable"}]}"#,
            MediaType::Anime
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}},"errors":[{"message":"partial error"}]}"#,
            MediaType::Anime
        ));
        assert!(!is_cacheable_media_search_response(
            r#"{"data":{"Page":{"characters":[{"id":1}]}}}"#,
            MediaType::Anime
        ));

        assert!(is_cacheable_character_search_response(
            r#"{"data":{"Page":{"characters":[{"id":40}]}}}"#
        ));
        assert!(!is_cacheable_character_search_response(
            r#"{"data":{"Page":{"characters":[]}}}"#
        ));
        assert!(!is_cacheable_character_search_response(
            r#"{"data":{"Page":{"characters":null}}}"#
        ));
        assert!(!is_cacheable_character_search_response(
            r#"{"data":{"Page":{"characters":[null]}}}"#
        ));
        assert!(!is_cacheable_character_search_response(
            r#"{"data":null,"errors":[{"message":"search unavailable"}]}"#
        ));
        assert!(!is_cacheable_character_search_response(
            r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}"#
        ));
    }

    mod prop_tests {
        use super::*;
        use proptest::prelude::*;

        #[tracing::instrument(skip(input))]
        fn reference_kana_spaced_romaji(input: &str) -> String {
            let chars: Vec<char> = input.chars().collect();
            let mut segments: Vec<String> = Vec::default();
            let mut current = String::default();

            for (index, &ch) in chars.iter().enumerate() {
                let is_medial_particle =
                    matches!(ch, 'の' | 'ノ') && index > 0 && index + 1 < chars.len();
                if is_medial_particle {
                    if !current.is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    segments.push(ch.to_string());
                } else {
                    current.push(ch);
                }
            }
            if !current.is_empty() {
                segments.push(current);
            }

            segments
                .into_iter()
                .map(|segment| segment.to_romaji())
                .collect::<Vec<_>>()
                .join(" ")
        }

        #[tracing::instrument]
        fn kana_title_strategy() -> impl Strategy<Value = String> {
            const ALPHABET: &[char] = &[
                'あ', 'い', 'う', 'え', 'お', 'か', 'き', 'く', 'け', 'こ', 'さ', 'し', 'す', 'た',
                'な', 'は', 'ま', 'や', 'ら', 'わ', 'の', 'ノ', 'ア', 'イ', 'ウ', 'カ', 'キ', 'メ',
                'ツ', 'ヤ', 'バ',
            ];
            proptest::collection::vec(proptest::sample::select(ALPHABET), 0..24)
                .prop_map(|chars| chars.into_iter().collect())
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 192,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn kana_particle_splitting_matches_char_boundary_specification(
                input in kana_title_strategy()
            ) {
                let actual = kana_to_particle_spaced_romaji(&input);
                let expected = reference_kana_spaced_romaji(&input);
                prop_assert_eq!(actual, expected);
            }
        }
    }
}
