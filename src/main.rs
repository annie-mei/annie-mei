#![recursion_limit = "256"]

use std::env;
use std::sync::Arc;
use std::time::Instant;

use clap::{Parser, Subcommand};
use sentry::integrations::tracing as sentry_tracing;
use tracing::{Instrument, info, info_span, instrument, warn};
use tracing_subscriber::{EnvFilter, prelude::*, util::SubscriberInitExt};

use serenity::{
    async_trait,
    client::{Client, Context, EventHandler},
    gateway::ActivityData,
    model::{
        application::{Command, Interaction},
        gateway::Ready,
    },
    prelude::*,
};

use annie_mei::{
    commands::{self, context::CommandContext},
    utils::{
        channel::is_nsfw_channel,
        database::{DatabasePoolKey, create_pool, run_migrations},
        llm::{GeminiClient, GeminiClientKey, configured_model_name},
        oauth::{OAuthContextConfigKey, load_context_config},
        posthog::{CommandTelemetryContext, PostHogClient},
        privacy::{hash_discord_id, hash_user_id, redact_url_credentials},
        requests::anilist::AniListClient,
        statics::{DISCORD_TOKEN, ENV, SENTRY_DSN, SENTRY_TRACES_SAMPLE_RATE},
        tls::install_rustls_crypto_provider,
    },
};

/// Annie Mei Discord Bot
#[derive(Parser)]
#[command(name = "annie-mei")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "A Discord bot for anime and manga information", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Compute the hashed user ID for Sentry log lookup
    Hash {
        /// The Discord user ID to hash
        user_id: u64,
    },
    /// Check the three fixed AniList release journeys without starting the bot
    ReleaseSmoke,
}

struct Handler {
    posthog: Option<Arc<PostHogClient>>,
    environment: Option<String>,
    anilist: AniListClient,
}

#[async_trait]
impl EventHandler for Handler {
    #[instrument(name = "discord.interaction_create", skip_all)]
    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(mut command) => {
                let received = Instant::now();
                let guild_id = command
                    .guild_id
                    .map(|guild_id| hash_discord_id(guild_id.get()).to_string());
                let command_span = info_span!(
                    "discord.command",
                    command_name = %command.data.name,
                    user_id = %hash_user_id(command.user.id.get()),
                    guild_id = guild_id.as_deref()
                );

                async {
                    info!("Received command interaction");
                    self.capture_command_hit(&ctx, &command);
                    let command_ctx = CommandContext::from_serenity(&ctx, &self.anilist);
                    commands::dispatch_command(&command_ctx, &mut command, received).await;
                }
                .instrument(command_span)
                .await;
            }
            Interaction::Component(mut component) => {
                let guild_id = component
                    .guild_id
                    .map(|guild_id| hash_discord_id(guild_id.get()).to_string());
                let component_span = info_span!(
                    "discord.component",
                    custom_id = %component.data.custom_id,
                    user_id = %hash_user_id(component.user.id.get()),
                    guild_id = guild_id.as_deref()
                );

                async {
                    info!("Received component interaction");
                    let command_ctx = CommandContext::from_serenity(&ctx, &self.anilist);
                    commands::dispatch_component(&command_ctx, &mut component).await;
                }
                .instrument(component_span)
                .await;
            }
            _ => {}
        }
    }

    #[instrument(name = "discord.ready", skip_all)]
    async fn ready(&self, ctx: Context, ready: Ready) {
        let commands = commands::command_definitions();

        let registration = Command::set_global_commands(&ctx.http, commands.clone()).await;
        let status = match registration {
            Ok(registered) if registration_matches(&commands, &registered) => "passed",
            Ok(_) => "mismatched",
            Err(_) => "failed",
        };

        ctx.set_activity(Some(ActivityData::listening("/help")));

        info!(target: "annie_mei_readiness", "Global command registration: {status}");
        info!(target: "annie_mei_readiness", "{} is connected!", ready.user.name);
    }
}

#[instrument(skip_all)]
fn registration_matches(
    expected: &[serenity::builder::CreateCommand],
    registered: &[Command],
) -> bool {
    registered.len() == expected.len()
        && expected.iter().all(|command| {
            let Ok(definition) = serde_json::to_value(command) else {
                return false;
            };
            registered.iter().any(|actual| {
                definition["name"] == actual.name
                    && definition["description"] == actual.description
                    && actual.kind == serenity::all::CommandType::ChatInput
                    && definition["nsfw"] == actual.nsfw
                    && serde_json::to_value(&actual.options)
                        .is_ok_and(|options| options == definition["options"])
            })
        })
}

impl Handler {
    #[instrument(name = "posthog.capture_command_hit", skip(self, ctx, command))]
    fn capture_command_hit(&self, ctx: &Context, command: &serenity::all::CommandInteraction) {
        let Some(posthog) = self.posthog.clone() else {
            return;
        };

        let ctx = CommandContext::from_serenity(ctx, &self.anilist);
        let distinct_id = Some(hash_user_id(command.user.id.get()).to_string());
        let guild_id = command
            .guild_id
            .map(|guild_id| hash_discord_id(guild_id.get()).to_string());
        let command_name = command.data.name.clone();
        let environment = self.environment.clone();
        let is_dm = command.guild_id.is_none();
        let channel_guild_id = command.guild_id;
        let channel_id = command.channel_id;

        tokio::spawn(
            async move {
                let event = posthog.build_command_hit_event(&CommandTelemetryContext {
                    distinct_id,
                    guild_id,
                    command: command_name,
                    environment,
                    is_dm,
                    channel_nsfw: is_nsfw_channel(&ctx, channel_id, channel_guild_id).await,
                });

                if let Err(error) = posthog.capture(event).await {
                    warn!(error = %error, "PostHog command hit capture failed");
                }
            }
            .instrument(tracing::Span::current()),
        );
    }
}

#[tokio::main]
#[instrument(name = "app.main")]
async fn main() {
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Hash { user_id }) => {
            println!("{}", hash_user_id(user_id));
            return;
        }
        Some(Commands::ReleaseSmoke) => {
            // No bot credentials, database, Gateway, or application telemetry.
            if let Ok(client) = AniListClient::production() {
                println!("{}", commands::release_smoke::run(&client).await);
            }
            return;
        }
        None => {}
    }

    // Default: run the bot
    install_rustls_crypto_provider();

    let environment = env::var(ENV).expect("Expected an environment in the environment");
    let telemetry_environment = Some(environment.clone());
    let sentry_dsn = env::var(SENTRY_DSN).expect("Expected a sentry dsn in the environment");
    let sentry_traces_sample_rate_raw = env::var(SENTRY_TRACES_SAMPLE_RATE).ok();
    let (sentry_traces_sample_rate, sentry_traces_sample_rate_invalid) =
        match sentry_traces_sample_rate_raw {
            Some(raw) => match raw.parse::<f32>() {
                Ok(rate) => (rate.clamp(0.0, 1.0), None),
                Err(_) => (0.0, Some(raw)),
            },
            None => (0.0, None),
        };

    let _guard = sentry::init((
        sentry_dsn,
        sentry::ClientOptions::new()
            .maybe_release(sentry::release_name!())
            .environment(environment)
            .traces_sample_rate(sentry_traces_sample_rate)
            .before_send(|mut event| {
                // Redact URLs with credentials from exception messages
                for exception in event.exception.values.iter_mut() {
                    if let Some(ref mut value) = exception.value {
                        *value = redact_url_credentials(value);
                    }
                }

                // Redact URLs from the event message
                if let Some(ref mut message) = event.message {
                    *message = redact_url_credentials(message);
                }

                // Redact URLs from breadcrumb messages
                for breadcrumb in event.breadcrumbs.values.iter_mut() {
                    if let Some(ref mut message) = breadcrumb.message {
                        *message = redact_url_credentials(message);
                    }
                }

                Some(event)
            })
            .before_send_log(|mut log| {
                log.body = redact_url_credentials(&log.body);
                Some(log)
            }),
    ));

    // Deployment waits for these two startup events even on quiet hosts.
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,serenity=warn"))
        .add_directive(
            "annie_mei_readiness=info"
                .parse()
                .expect("valid readiness filter"),
        )
        .add_directive(
            "annie_mei_delivery=info"
                .parse()
                .expect("valid delivery filter"),
        );
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .finish();

    subscriber.with(sentry_tracing::layer()).init();

    info!(version = env!("CARGO_PKG_VERSION"), "Annie Mei starting");
    info!(model = %configured_model_name(), "LLM model configured");
    let posthog_client = PostHogClient::from_env().map(Arc::new);
    let gemini_client = match GeminiClient::from_env_with_system_prompt(
        commands::search::prompts::SEARCH_SYSTEM_PROMPT,
    )
    .and_then(|client| client.with_temperature(0.0))
    .map(|client| client.with_posthog(posthog_client.clone()))
    {
        Ok(client) => Some(Arc::new(client)),
        Err(error) => {
            warn!(error = %error, "LLM client unavailable; natural-language search will use fallback search");
            None
        }
    };

    if let Some(invalid_value) = sentry_traces_sample_rate_invalid {
        warn!(
            invalid_value = %invalid_value,
            fallback_sample_rate = sentry_traces_sample_rate,
            "Invalid SENTRY_TRACES_SAMPLE_RATE; defaulting to 0.0"
        );
    }

    if sentry_traces_sample_rate > 0.0 {
        info!(
            sample_rate = sentry_traces_sample_rate,
            "Sentry trace sampling enabled"
        );
    }

    info!("Initializing database connection pool");
    let database_pool = create_pool().await;

    info!("Running database migrations");
    run_migrations(&database_pool)
        .await
        .expect("Failed to run database migrations");

    info!("Loading OAuth configuration");
    let oauth_config = load_context_config().expect("Failed to load OAuth context config");

    let token = env::var(DISCORD_TOKEN).expect("Expected a token in the environment");
    let intents = GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::GUILD_PRESENCES
        | GatewayIntents::GUILDS;

    info!("Creating Discord client");
    let anilist = AniListClient::production().expect("Failed to create AniList client");
    let mut client = Client::builder(&token, intents)
        .event_handler(Handler {
            posthog: posthog_client,
            environment: telemetry_environment,
            anilist,
        })
        .await
        .expect("Err creating client");

    {
        let mut data = client.data.write().await;
        data.insert::<DatabasePoolKey>(database_pool);
        data.insert::<OAuthContextConfigKey>(Arc::new(oauth_config));
        if let Some(gemini_client) = gemini_client {
            data.insert::<GeminiClientKey>(gemini_client);
        }
    }

    info!("Starting Discord client");
    tokio::select! {
        result = client.start() => {
            if let Err(why) = result {
                tracing::error!(error = %why, "Discord client error");
            }
        }
        _ = tokio::signal::ctrl_c() => {
            info!("Received shutdown signal");
        }
    }

    info!("Shutting down");
    client.shard_manager.shutdown_all().await;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn registration_requires_the_catalog_options() {
        let expected = [commands::character::command::register()];
        let mut registered: Command = serde_json::from_value(json!({
            "id": "1", "application_id": "2", "version": "3", "type": 1,
            "name": "character", "description": "Look up AniList character details",
            "options": [
                {"type": 3, "name": "search", "description": "AniList character ID or search term", "required": true},
                {"type": 3, "name": "spoilers", "description": "Whether to include spoiler aliases and spoiler description content", "required": true,
                 "choices": [{"name": "Allow", "value": "allow"}, {"name": "Disallow", "value": "disallow"}]}
            ]
        })).expect("valid Discord registration response");

        assert!(registration_matches(
            &expected,
            std::slice::from_ref(&registered)
        ));
        registered.options[1].required = false;
        assert!(!registration_matches(&expected, &[registered]));
    }
}
