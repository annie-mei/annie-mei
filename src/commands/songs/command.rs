use crate::{
    commands::{
        context::CommandContext,
        input_validation::validate_search_term,
        latency::{ReplyKind, spawn_song_blocking},
        response,
        songs::fetcher::{SongFetchResult, fetcher as SongFetcher},
    },
    models::mal_response::{MalResponse, ParsedSong},
    utils::{
        privacy::configure_sentry_scope, spotify::enrich_songs_with_spotify,
        statics::NOT_FOUND_ANIME,
    },
};

use serde_json::json;
use serenity::{
    all::{
        CommandDataOption, CommandDataOptionValue, CommandInteraction, CreateCommandOption,
        CreateEmbed, EditInteractionResponse,
    },
    builder::CreateCommand,
    model::application::CommandOptionType,
};

use tracing::{error, info, instrument};

const SEARCH_OPTION: &str = "search";

pub fn register() -> CreateCommand {
    CreateCommand::new("songs")
        .description("Find anime opening and ending theme songs")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                SEARCH_OPTION,
                "AniList ID or anime search term",
            )
            .required(true),
        )
}

#[instrument(name = "command.songs.parse_options", skip(options))]
fn parse_songs_options(options: &[CommandDataOption]) -> Option<String> {
    options
        .iter()
        .find(|option| option.name == SEARCH_OPTION)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(search_term) => Some(search_term.clone()),
            _ => None,
        })
}

#[instrument(name = "command.songs.run", skip(ctx, interaction))]
pub async fn run(ctx: &CommandContext, interaction: &mut CommandInteraction) {
    let _ = response::defer(&ctx.http, interaction, false).await;

    let user = &interaction.user;

    let Some(search_term) = parse_songs_options(&interaction.data.options) else {
        let builder = EditInteractionResponse::new()
            .content("Tell me what to look up with `search:<anime title or AniList ID>`.");
        let _ = response::edit(&ctx.http, interaction, builder, ReplyKind::Rejected).await;
        return;
    };

    configure_sentry_scope("Songs", user.id.get(), Some(json!(search_term.clone())));

    info!("Got command 'songs' with args: {search_term:#?}");

    if let Err(err) = validate_search_term(&search_term) {
        let builder = EditInteractionResponse::new().content(format!(
            "I couldn't use that search: {err}. Try an anime title or AniList ID."
        ));
        let _ = response::edit(&ctx.http, interaction, builder, ReplyKind::Rejected).await;
        return;
    }

    let response = SongFetcher(&ctx.anilist, CommandDataOptionValue::String(search_term)).await;

    let (builder, kind) = match response {
        SongFetchResult::Found(mal_response) => {
            // Pure parsing — no I/O, no spawn_blocking needed
            let openings = mal_response.parse_openings();
            let endings = mal_response.parse_endings();

            // Narrow spawn_blocking: only the sync Spotify + Redis I/O
            let (openings, endings) = match spawn_song_blocking(move || {
                enrich_song_sections(openings, endings)
            })
            .await
            {
                Ok(result) => result,
                Err(err) => {
                    error!(error = %err, "spawn_blocking panicked during Spotify enrichment");
                    let builder = EditInteractionResponse::new().content(
                        "I found the anime, but something went wrong while checking theme song links. Please try again later.",
                    );
                    let _ =
                        response::edit(&ctx.http, interaction, builder, ReplyKind::Fallback).await;
                    return;
                }
            };

            // Pure formatting — no I/O, no spawn_blocking needed
            let builder = EditInteractionResponse::new().embed(songs_embed(
                &mal_response,
                &openings,
                &endings,
            ));
            (builder, ReplyKind::Success)
        }
        SongFetchResult::AnimeNotFound => {
            let builder = EditInteractionResponse::new().content(NOT_FOUND_ANIME);
            (builder, ReplyKind::Fallback)
        }
        SongFetchResult::AnimeNotFoundOnMal => {
            let builder = EditInteractionResponse::new().content(
                "I found that anime on AniList, but couldn't find a MyAnimeList page for its theme songs.",
            );
            (builder, ReplyKind::Fallback)
        }
        SongFetchResult::FetchError => {
            let builder = EditInteractionResponse::new()
                .content("I couldn't fetch theme song data right now. Please try again later.");
            (builder, ReplyKind::Fallback)
        }
    };
    let _ = response::edit(&ctx.http, interaction, builder, kind).await;
}

#[instrument(skip_all)]
fn songs_embed(
    mal_response: &MalResponse,
    openings: &[ParsedSong],
    endings: &[ParsedSong],
) -> CreateEmbed {
    let mut title = mal_response.transform_title();
    if let Some((end, _)) = title.char_indices().nth(256) {
        title.truncate(end);
    }

    let (openings, endings) = mal_response.format_song_sections(openings, endings);
    // Two capped song fields, the title and the short MAL link stay well below
    // Discord's 6,000-character allowance for the whole embed.
    let embed = CreateEmbed::new()
        .title(title)
        .field("Opening themes", openings, false)
        .field("Ending themes", endings, false)
        .field("Source", mal_response.transform_mal_link(), false);

    if let Some(thumbnail) = mal_response.transform_thumbnail() {
        embed.thumbnail(thumbnail)
    } else {
        embed
    }
}

#[instrument(name = "songs.enrich_spotify_section", skip(openings, endings), fields(openings_len = openings.len(), endings_len = endings.len()))]
fn enrich_song_sections(
    mut openings: Vec<ParsedSong>,
    mut endings: Vec<ParsedSong>,
) -> (Vec<ParsedSong>, Vec<ParsedSong>) {
    let opening_count = openings.len();
    openings.append(&mut endings);
    enrich_songs_with_spotify(&mut openings);
    let endings = openings.split_off(opening_count);
    (openings, endings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string_option(name: &str, value: &str) -> CommandDataOption {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "type": 3,
            "value": value
        }))
        .expect("option should deserialize")
    }

    fn integer_option(name: &str, value: i64) -> CommandDataOption {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "type": 4,
            "value": value
        }))
        .expect("option should deserialize")
    }

    #[test]
    fn parse_songs_options_extracts_search_term() {
        let options = vec![string_option(SEARCH_OPTION, "Fullmetal Alchemist")];

        assert_eq!(
            parse_songs_options(&options),
            Some("Fullmetal Alchemist".to_string())
        );
    }

    #[test]
    fn parse_songs_options_handles_missing_options() {
        assert_eq!(parse_songs_options(&[]), None);
    }

    #[test]
    fn parse_songs_options_ignores_incorrectly_typed_options() {
        let options = vec![integer_option(SEARCH_OPTION, 5114)];

        assert_eq!(parse_songs_options(&options), None);
    }

    #[test]
    fn parse_songs_options_ignores_unknown_options() {
        let options = vec![string_option("query", "Fullmetal Alchemist")];

        assert_eq!(parse_songs_options(&options), None);
    }

    fn song_without_artist(song_name: &str, display_number: u32) -> ParsedSong {
        ParsedSong {
            display_number,
            song_name: song_name.to_string(),
            romaji_name: song_name.to_string(),
            kana_name: None,
            artist_names: None,
            episode_numbers: None,
            spotify_url: None,
        }
    }

    #[test]
    fn songs_embed_keeps_complete_links_at_and_above_the_field_limit() {
        let url = "https://open.spotify.com/track/0123456789012345678901";
        let linked_song = |name: &str, number| ParsedSong {
            spotify_url: Some(url.to_string()),
            ..song_without_artist(name, number)
        };
        let finale = format!("2. [**終曲**]({url})");
        let prefix = "曲".repeat(1024 - format!("1. [****]({url})\n{finale}").chars().count());
        let first_row = format!("1. [**{prefix}**]({url})");
        let exact = [linked_song(&prefix, 1), linked_song("終曲", 2)];
        let over = [linked_song(&prefix, 1), linked_song("終曲🌙", 2)];
        // The opening row alone leaves too little room for a notice once the
        // next row overflows. The ending section should still retain its prefix.
        let nearly_full = format!("{prefix}{}", "歌".repeat(finale.chars().count()));
        let over_with_no_room = [linked_song(&nearly_full, 1), linked_song("終曲", 2)];
        let title = "夜🌙".repeat(128);
        let mal_response = serde_json::from_value(json!({
            "id": 5114,
            "title": format!("{title}終"),
            "main_picture": {"large": "https://example.com/anime.jpg"},
        }))
        .expect("valid MAL response");

        let exact_embed = serde_json::to_value(songs_embed(&mal_response, &exact, &exact))
            .expect("serializable theme embed");
        for index in [0, 1] {
            assert_eq!(
                exact_embed["fields"][index]["value"],
                format!("{first_row}\n{finale}")
            );
        }

        let embed = serde_json::to_value(songs_embed(&mal_response, &over_with_no_room, &over))
            .expect("serializable theme embed");
        assert_eq!(embed["title"], title);
        assert_eq!(embed["thumbnail"]["url"], "https://example.com/anime.jpg");
        assert_eq!(
            embed["fields"],
            json!([
                {"name": "Opening themes", "value": "… Some theme songs omitted.", "inline": false},
                {"name": "Ending themes", "value": format!("{first_row}\n… Some theme songs omitted."), "inline": false},
                {"name": "Source", "value": "[MyAnimeList](https://www.myanimelist.net/anime/5114)", "inline": false},
            ])
        );
    }

    #[test]
    fn songs_embed_notices_the_entry_cap_and_combined_overflow() {
        let themes = |name: &str, count| {
            (1..=count)
                .map(|number| {
                    json!({
                        "id": number,
                        "anime_id": 5114,
                        "text": format!("#{number}: \"{name} {number}\" by Artist"),
                    })
                })
                .collect::<Vec<_>>()
        };
        let expected_short = (1..=10)
            .map(|number| format!("{number}. Song {number} by Artist"))
            .collect::<Vec<_>>()
            .join("\n");
        let expected_capped = format!("{expected_short}\n… Some theme songs omitted.");
        let long_name = "曲".repeat(180);
        let expected_long = (1..=5)
            .map(|number| format!("{number}. {long_name} {number} by Artist"))
            .collect::<Vec<_>>()
            .join("\n");
        let expected_combined = format!("{expected_long}\n… Some theme songs omitted.");

        for (openings, endings, expected_openings, expected_endings) in [
            (
                themes("Song", 11),
                themes("Song", 10),
                &expected_capped,
                &expected_short,
            ),
            (
                themes("Song", 10),
                themes("Song", 11),
                &expected_short,
                &expected_capped,
            ),
            (
                themes("Song", 11),
                themes(&long_name, 11),
                &expected_capped,
                &expected_combined,
            ),
        ] {
            let mal: MalResponse = serde_json::from_value(json!({
                "id": 5114,
                "title": "Example",
                "opening_themes": openings,
                "ending_themes": endings,
            }))
            .expect("valid MAL response");
            let embed = serde_json::to_value(songs_embed(
                &mal,
                &mal.parse_openings(),
                &mal.parse_endings(),
            ))
            .expect("serializable theme embed");
            assert_eq!(
                embed["fields"][0]["value"].as_str(),
                Some(expected_openings.as_str())
            );
            assert_eq!(
                embed["fields"][1]["value"].as_str(),
                Some(expected_endings.as_str())
            );
        }
    }

    #[test]
    fn enrich_song_sections_leaves_songs_without_artists_unchanged() {
        let openings = vec![song_without_artist("Opening Song", 1)];
        let endings = vec![song_without_artist("Ending Song", 2)];

        let (openings, endings) = enrich_song_sections(openings, endings);

        assert_eq!(openings.len(), 1);
        assert_eq!(endings.len(), 1);
        assert_eq!(openings[0].song_name, "Opening Song");
        assert_eq!(endings[0].song_name, "Ending Song");
        assert!(openings[0].spotify_url.is_none());
        assert!(endings[0].spotify_url.is_none());
    }
}
