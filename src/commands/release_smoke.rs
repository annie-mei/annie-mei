//! Read-only checks of the search and embed code, without Discord or Redis.

use serde_json::{Value, json};
use tracing::instrument;

use crate::{
    commands::{
        anime::command::handle_anime, character::command::handle_character,
        manga::command::handle_manga, response::CommandResponse,
    },
    models::{
        anilist_anime::Anime,
        anilist_character::Character,
        anilist_manga::Manga,
        fetcher::{
            AnimeConfig, Argument, CharacterConfig, MangaConfig, Response, fetch, fetch_character,
        },
        media_type::MediaType,
        settings::TitleDisplayPreference,
        transformers::Transformers,
    },
    utils::requests::anilist::AniListClient,
};

/// Three fixed public searches; return only per-command verdicts.
#[instrument(skip(client))]
pub async fn run(client: &AniListClient) -> Value {
    let preference = TitleDisplayPreference::Matched;
    let anime_config = AnimeConfig::new(Argument::Search("Cowboy Bebop".into()));
    let anime = fetch::<Anime>(client, &anime_config, MediaType::Anime, false).await;
    let anime_status = match anime {
        None => "unverified",
        Some((anime, variant)) => {
            let correct_kind =
                anime.get_type() == "anime" && anime.get_id() == 1 && !anime.is_adult();
            let response = handle_anime(Some(anime), None, Some(variant), preference);
            verdict(
                correct_kind
                    && matches_embed(response, "Cowboy Bebop", "https://anilist.co/anime/1"),
            )
        }
    };

    let manga_config = MangaConfig::new(Argument::Search("One Piece".into()));
    let manga = fetch::<Manga>(client, &manga_config, MediaType::Manga, false).await;
    let manga_status = match manga {
        None => "unverified",
        Some((manga, variant)) => {
            let correct_kind =
                manga.get_type() == "manga" && manga.get_id() == 30013 && !manga.is_adult();
            let response = handle_manga(Some(manga), None, Some(variant), preference);
            verdict(
                correct_kind
                    && matches_embed(response, "One Piece", "https://anilist.co/manga/30013"),
            )
        }
    };

    let character_config = CharacterConfig::new(Argument::Search("Spike Spiegel".into()));
    let character = fetch_character(client, &character_config, false, false).await;
    let character_status = match character {
        None => "unverified",
        Some(character) => {
            let correct_entity = character.id() == 1 && !character.media_is_all_adult();
            let response = handle_character(Some(character), false, false);
            verdict(
                correct_entity
                    && matches_embed(response, "Spike Spiegel", "https://anilist.co/character/1")
                    && spoiler_guard(),
            )
        }
    };

    json!({"anime": anime_status, "manga": manga_status, "character": character_status})
}

#[instrument]
fn verdict(passed: bool) -> &'static str {
    if passed { "passed" } else { "mismatched" }
}

#[instrument(skip_all)]
fn matches_embed(response: CommandResponse, name: &str, url: &str) -> bool {
    let CommandResponse::Embed(embed) = response else {
        return false;
    };
    let Ok(embed) = serde_json::to_value(embed) else {
        return false;
    };
    embed["url"] == url
        && embed["title"]
            .as_str()
            .is_some_and(|title| title.eq_ignore_ascii_case(name))
}

// Spike's live result may contain no spoilers. Check the same renderer with
// marked content as a positive control so a broken filter cannot pass vacuously.
#[instrument]
fn spoiler_guard() -> bool {
    let Ok(character) = serde_json::from_value::<Character>(json!({
        "id": 1,
        "name": {"full": "Release fixture"},
        "siteUrl": "https://example.invalid/character/1",
        "description": "Public description. <span class=\"markdown_spoiler\">Release spoiler fixture</span>"
    })) else {
        return false;
    };
    [false, true].into_iter().all(|allow_spoilers| {
        let CommandResponse::Embed(embed) =
            handle_character(Some(character.clone()), false, allow_spoilers)
        else {
            return false;
        };
        let Ok(embed) = serde_json::to_value(embed) else {
            return false;
        };
        embed["description"].as_str().is_some_and(|description| {
            description.contains("Public description.")
                && description.contains("Release spoiler fixture") == allow_spoilers
        })
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use httpmock::{Method::POST, MockServer};
    use url::Url;

    use super::*;

    #[tokio::test]
    async fn smoke_verdicts_require_the_expected_link_and_a_usable_response() {
        let server = MockServer::start_async().await;
        let client = AniListClient::new(
            Url::parse(&server.base_url()).expect("mock URL"),
            Duration::from_secs(2),
        )
        .expect("mock client");
        let anime = server
            .mock_async(|when, then| {
                when.method(POST).body_includes("Cowboy Bebop");
                then.status(200).json_body(json!({"data": {"Page": {"media": [{
                "id": 1, "type": "ANIME", "title": {"romaji": "Cowboy Bebop"},
                "siteUrl": "https://anilist.co/anime/1", "genres": [], "tags": [], "coverImage": {}
            }]}}}));
            })
            .await;
        let manga = server.mock_async(|when, then| {
            when.method(POST).body_includes("One Piece");
            then.status(200).json_body(json!({"data": {"Page": {"media": [{
                "id": 30013, "type": "MANGA", "title": {"romaji": "One Piece"},
                "siteUrl": "https://anilist.co/anime/30013", "genres": [], "tags": [], "coverImage": {}
            }]}}}));
        }).await;
        let character = server
            .mock_async(|when, then| {
                when.method(POST).body_includes("Spike Spiegel");
                then.status(503);
            })
            .await;

        assert_eq!(
            run(&client).await,
            json!({"anime": "passed", "manga": "mismatched", "character": "unverified"})
        );
        character.assert_async().await;
        character.delete_async().await;
        let character = server.mock_async(|when, then| {
            when.method(POST).body_includes("Spike Spiegel");
            then.status(200).json_body(json!({"data": {"Page": {"characters": [{
                "id": 1, "name": {"full": "Spike Spiegel"}, "siteUrl": "https://anilist.co/character/1"
            }]}}}));
        }).await;

        assert_eq!(run(&client).await["character"], "passed");
        anime.assert_calls_async(2).await;
        manga.assert_calls_async(2).await;
        character.assert_async().await;
    }
}
