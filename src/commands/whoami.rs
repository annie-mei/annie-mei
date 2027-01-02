use crate::{
    commands::{
        context::CommandContext,
        latency::ReplyKind,
        response::{self, CommandResponse},
    },
    models::db::oauth_credential::OAuthCredential,
    utils::{
        database::get_pool_from_context,
        privacy::{configure_sentry_scope, hash_user_id},
    },
};

use serenity::{
    all::{CommandInteraction, EditInteractionResponse},
    builder::CreateCommand,
};
use tracing::{error, instrument};

pub fn register() -> CreateCommand {
    CreateCommand::new("whoami").description("Show the AniList account linked to you")
}

#[instrument(name = "command.whoami.handle", skip(profile))]
pub fn handle_whoami(profile: Option<OAuthCredential>) -> CommandResponse {
    match profile {
        Some(profile) => CommandResponse::Content(format!(
            "You're linked to AniList as **{}**.\nProfile: <{}>",
            profile.anilist_display_name(),
            profile.anilist_profile_url()
        )),
        None => CommandResponse::Content(
            "No AniList account is linked yet. Run `/register` to connect one.".to_string(),
        ),
    }
}

#[instrument(name = "command.whoami.run", skip(ctx, interaction))]
pub async fn run(ctx: &CommandContext, interaction: &mut CommandInteraction) {
    let _ = response::defer(&ctx.http, interaction, true).await;

    let user = &interaction.user;
    configure_sentry_scope("WhoAmI", user.id.get(), None);

    let Some(database_pool) = get_pool_from_context(ctx).await else {
        let builder = EditInteractionResponse::new()
            .content("I can't reach my database right now. Please try again later.");
        let _ = response::edit(&ctx.http, interaction, builder, ReplyKind::Fallback).await;
        return;
    };

    let discord_id = user.id;
    let db_result = OAuthCredential::get_by_discord_id(discord_id, &database_pool).await;
    let kind = if db_result.is_ok() {
        ReplyKind::Success
    } else {
        ReplyKind::Fallback
    };

    let response = match db_result {
        Ok(profile) => handle_whoami(profile),
        Err(err) => {
            error!(
                error = %err,
                discord_user_id = %hash_user_id(discord_id.get()),
                "Failed to fetch whoami profile from database"
            );
            CommandResponse::Content(
                "I couldn't look up your AniList account right now. Please try again later."
                    .to_string(),
            )
        }
    };

    let builder = match response {
        CommandResponse::Content(content) => EditInteractionResponse::new().content(content),
        CommandResponse::Embed(embed) => EditInteractionResponse::new().embed(*embed),
        CommandResponse::Message(content) => EditInteractionResponse::new().content(content),
    };

    let _ = response::edit(&ctx.http, interaction, builder, kind).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oauth_credential(anilist_username: Option<&str>) -> OAuthCredential {
        OAuthCredential {
            discord_user_id: "123456789".to_string(),
            anilist_id: 4567,
            anilist_username: anilist_username.map(str::to_owned),
        }
    }

    #[test]
    fn handle_whoami_with_linked_profile_returns_anilist_username_and_url() {
        let response = handle_whoami(Some(oauth_credential(Some("AniUser"))));

        assert!(response.is_content(), "expected Content variant");
        let content = response.unwrap_content();
        assert!(
            content.contains("**AniUser**"),
            "expected AniList username in response"
        );
        assert!(
            content.contains("https://anilist.co/user/AniUser/"),
            "expected AniList profile URL in response"
        );
    }

    #[test]
    fn handle_whoami_without_username_falls_back_to_anilist_id() {
        let response = handle_whoami(Some(oauth_credential(None)));

        assert!(response.is_content(), "expected Content variant");
        let content = response.unwrap_content();
        assert!(
            content.contains("**AniList account ID 4567**"),
            "expected AniList ID fallback in response"
        );
        assert!(
            content.contains("https://anilist.co/user/4567/"),
            "expected numeric AniList profile URL fallback in response"
        );
    }

    #[test]
    fn handle_whoami_without_linked_profile_returns_register_guidance() {
        let response = handle_whoami(None);

        assert!(response.is_content(), "expected Content variant");
        let content = response.unwrap_content();
        assert!(
            content.contains("/register"),
            "expected /register guidance for unlinked users"
        );
    }
}
