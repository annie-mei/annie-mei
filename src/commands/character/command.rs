use crate::{
    commands::{
        context::CommandContext,
        input_validation::validate_search_term,
        latency::ReplyKind,
        response::{CommandResponse, defer_search, edit_search},
        traits::{AniListSource, CharacterDataSource},
    },
    models::anilist_character::Character,
    utils::{
        channel::is_nsfw_channel,
        privacy::configure_sentry_scope,
        statics::{NOT_FOUND_CHARACTER, NSFW_NOT_ALLOWED},
    },
};

use serde_json::json;
use serenity::{
    all::{CommandDataOption, CommandDataOptionValue, CommandInteraction, CreateCommandOption},
    builder::CreateCommand,
    model::application::CommandOptionType,
};
use tracing::{info, instrument};

const SEARCH_OPTION: &str = "search";
const SPOILERS_OPTION: &str = "spoilers";
const ALLOW_SPOILERS: &str = "allow";
const DISALLOW_SPOILERS: &str = "disallow";

pub fn register() -> CreateCommand {
    CreateCommand::new("character")
        .description("Look up AniList character details")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                SEARCH_OPTION,
                "AniList character ID or search term",
            )
            .required(true),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                SPOILERS_OPTION,
                "Whether to include spoiler aliases and spoiler description content",
            )
            .add_string_choice("Allow", ALLOW_SPOILERS)
            .add_string_choice("Disallow", DISALLOW_SPOILERS)
            .required(true),
        )
}

fn parse_character_options(options: &[CommandDataOption]) -> Option<(String, bool)> {
    let search_term = options
        .iter()
        .find(|option| option.name == SEARCH_OPTION)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(search_term) => Some(search_term.clone()),
            _ => None,
        })?;
    let allow_spoilers = options
        .iter()
        .find(|option| option.name == SPOILERS_OPTION)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(value) => match value.as_str() {
                ALLOW_SPOILERS => Some(true),
                DISALLOW_SPOILERS => Some(false),
                _ => None,
            },
            _ => None,
        })?;

    Some((search_term, allow_spoilers))
}

pub fn handle_character(
    character: Option<Character>,
    allow_adult_media: bool,
    allow_spoilers: bool,
) -> CommandResponse {
    match character {
        None => CommandResponse::Content(NOT_FOUND_CHARACTER.to_string()),
        Some(character_response) => CommandResponse::Embed(Box::new(
            character_response.transform_response_embed(allow_adult_media, allow_spoilers),
        )),
    }
}

#[instrument(name = "command.character.run", skip(ctx, interaction))]
pub async fn run(ctx: &CommandContext, interaction: &mut CommandInteraction) {
    let Some(ack_at_ms) = defer_search(&ctx.http, interaction, "character").await else {
        return;
    };

    let user = &interaction.user;

    let Some((search_term, allow_spoilers)) = parse_character_options(&interaction.data.options)
    else {
        let response = CommandResponse::Content(
            "Tell me which character to look up with `search:<name or AniList ID>`.".into(),
        );
        edit_search(
            &ctx.http,
            interaction,
            "character",
            ack_at_ms,
            ReplyKind::Rejected,
            response,
        )
        .await;
        return;
    };

    if let Err(err) = validate_search_term(&search_term) {
        let response = CommandResponse::Content(format!(
            "I couldn't use that search: {err}. Try a character name or AniList ID."
        ));
        edit_search(
            &ctx.http,
            interaction,
            "character",
            ack_at_ms,
            ReplyKind::Rejected,
            response,
        )
        .await;
        return;
    }

    configure_sentry_scope("Character", user.id.get(), Some(json!(search_term.clone())));

    info!(
        "Got command 'character' with search_term: {search_term}, allow_spoilers: {allow_spoilers}"
    );

    let source = AniListSource::new(&ctx.anilist);
    let character_result = source.fetch_character(&search_term, allow_spoilers).await;
    let allow_adult_media = if character_result
        .as_ref()
        .is_some_and(Character::has_adult_media)
    {
        is_nsfw_channel(ctx, interaction.channel_id, interaction.guild_id).await
    } else {
        false
    };

    if let Some(ref character) = character_result
        && character.media_is_all_adult()
        && !allow_adult_media
    {
        edit_search(
            &ctx.http,
            interaction,
            "character",
            ack_at_ms,
            ReplyKind::Rejected,
            CommandResponse::Content(NSFW_NOT_ALLOWED.into()),
        )
        .await;
        return;
    }

    let response = handle_character(character_result, allow_adult_media, allow_spoilers);

    let kind = response.lookup_reply_kind();
    edit_search(
        &ctx.http,
        interaction,
        "character",
        ack_at_ms,
        kind,
        response,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_character() -> Character {
        serde_json::from_value(serde_json::json!({
            "id": 40,
            "name": {
                "full": "Lelouch Lamperouge",
                "native": "ルルーシュ・ランペルージ",
                "alternative": [],
                "userPreferred": "Lelouch Lamperouge"
            },
            "image": {
                "large": "https://example.com/large.jpg",
                "medium": null
            },
            "description": "<p>A former prince.</p>",
            "gender": "Male",
            "dateOfBirth": { "year": null, "month": 12, "day": 5 },
            "age": "17",
            "bloodType": "A",
            "favourites": 1000,
            "siteUrl": "https://anilist.co/character/40",
            "media": { "nodes": [] }
        }))
        .expect("sample character JSON should deserialize")
    }

    #[test]
    fn character_not_found_returns_content_with_message() {
        let response = handle_character(None, false, false);

        assert!(response.is_content(), "expected Content variant");
        assert_eq!(response.unwrap_content(), NOT_FOUND_CHARACTER);
    }

    #[test]
    fn character_success_returns_embed() {
        let response = handle_character(Some(sample_character()), false, false);

        assert!(
            response.is_embed(),
            "expected Embed variant for a successful lookup"
        );
        let _embed = response.unwrap_embed();
    }

    #[test]
    fn parses_disallowed_spoilers_option() {
        let options: Vec<CommandDataOption> = serde_json::from_value(serde_json::json!([{
            "name": "search",
            "type": 3,
            "value": "Lust"
        }, {
            "name": "spoilers",
            "type": 3,
            "value": "disallow"
        }]))
        .expect("options deserialize");

        assert_eq!(
            parse_character_options(&options),
            Some(("Lust".to_string(), false))
        );
    }

    #[test]
    fn parses_allowed_spoilers_option() {
        let options: Vec<CommandDataOption> = serde_json::from_value(serde_json::json!([{
            "name": "search",
            "type": 3,
            "value": "Joy Boy"
        }, {
            "name": "spoilers",
            "type": 3,
            "value": "allow"
        }]))
        .expect("options deserialize");

        assert_eq!(
            parse_character_options(&options),
            Some(("Joy Boy".to_string(), true))
        );
    }
}
