//! Transport-agnostic command response types.
//!
//! This module defines [`CommandResponse`], which represents the *intent* of a
//! command handler without coupling to Discord transport (defer / respond / edit).
//!
//! ## Adding a new command (testable pattern)
//!
//! 1. Write a **core handler** function that accepts plain data and returns
//!    `CommandResponse`. This function must not touch `Context` or
//!    `CommandInteraction`.
//! 2. Write a thin **adapter** (`run`) that extracts arguments from the
//!    interaction, calls the core handler, and maps `CommandResponse` to the
//!    appropriate Serenity calls.
//! 3. Write tests against the core handler — no Discord token needed.

use serenity::{
    all::{
        CommandInteraction, CreateEmbed, CreateInteractionResponse, EditInteractionResponse,
        Message,
    },
    http::{Http, HttpError},
};
use tracing::{info, instrument};

use crate::utils::statics::INVOCATION_ID;

use super::latency::{self, ReplyKind};

/// The intended response from a slash-command handler.
///
/// Adapters inspect this value and translate it into the correct Serenity call
/// (immediate reply, deferred edit, etc.).
#[derive(Debug)]
pub enum CommandResponse {
    /// A plain-text immediate reply (no defer required).
    ///
    /// Used by lightweight commands like `/ping`.
    Message(String),

    /// A plain-text deferred reply (adapter should defer first, then edit).
    ///
    /// Used when the command did async work but the result is just text
    /// (e.g. a not-found message).
    Content(String),

    /// An embed deferred reply (adapter should defer first, then edit).
    ///
    /// Used when the command produces a rich embed (e.g. `/anime` success).
    ///
    /// Boxed to avoid a large size difference between enum variants.
    Embed(Box<CreateEmbed>),
}

impl CommandResponse {
    #[instrument(skip_all, level = "trace")]
    pub(super) fn lookup_reply_kind(&self) -> ReplyKind {
        match self {
            Self::Embed(_) => ReplyKind::Success,
            Self::Content(_) | Self::Message(_) => ReplyKind::Fallback,
        }
    }
}

#[instrument(skip_all, level = "trace")]
pub(super) async fn defer(
    http: &Http,
    interaction: &CommandInteraction,
    ephemeral: bool,
) -> serenity::Result<()> {
    latency::discord(true, None, async {
        if ephemeral {
            interaction.defer_ephemeral(http).await
        } else {
            interaction.defer(http).await
        }
    })
    .await
}

#[instrument(skip_all, level = "trace")]
pub(super) async fn reply(
    http: &Http,
    interaction: &CommandInteraction,
    response: CreateInteractionResponse,
) -> serenity::Result<()> {
    latency::discord(
        true,
        Some(ReplyKind::Success),
        interaction.create_response(http, response),
    )
    .await
}

#[instrument(skip_all, level = "trace")]
pub(super) async fn edit(
    http: &Http,
    interaction: &CommandInteraction,
    response: EditInteractionResponse,
    kind: ReplyKind,
) -> serenity::Result<Message> {
    latency::discord(false, Some(kind), interaction.edit_response(http, response)).await
}

/// Record Discord's acknowledgement separately from the eventual reply.
#[instrument(skip(http, interaction))]
pub(super) async fn defer_search(
    http: &Http,
    interaction: &CommandInteraction,
    command: &'static str,
) -> Option<i64> {
    let result = defer(http, interaction, false).await;
    let ack_at_ms = chrono::Utc::now().timestamp_millis();
    record_delivery(
        command,
        "ack",
        result.as_ref().err().map_or("accepted", delivery_error),
        ack_at_ms,
    );
    result.ok().map(|()| ack_at_ms)
}

#[instrument(skip(http, interaction, response))]
pub(super) async fn edit_search(
    http: &Http,
    interaction: &CommandInteraction,
    command: &'static str,
    ack_at_ms: i64,
    kind: ReplyKind,
    response: CommandResponse,
) {
    let (edit, expected_embed) = match response {
        CommandResponse::Embed(embed) => (EditInteractionResponse::new().embed(*embed), true),
        CommandResponse::Content(text) | CommandResponse::Message(text) => {
            (EditInteractionResponse::new().content(text), false)
        }
    };
    let outcome = match self::edit(http, interaction, edit, kind).await {
        Ok(reply) if expected_embed && reply.embeds.len() == 1 => "expected",
        Ok(_) if expected_embed => "unexpected",
        Ok(_) => "fallback",
        Err(error) => delivery_error(&error),
    };
    record_delivery(command, "reply", outcome, ack_at_ms);
}

#[instrument(skip_all)]
fn delivery_error(error: &serenity::Error) -> &'static str {
    match error {
        serenity::Error::Http(HttpError::Request(error)) if error.is_timeout() => "timeout",
        serenity::Error::Http(HttpError::UnsuccessfulRequest(_)) => "rejected",
        _ => "transport_error",
    }
}

#[instrument(skip_all)]
fn record_delivery(command: &str, stage: &str, outcome: &str, ack_at_ms: i64) {
    // Do not attach the interaction span, which has user-level context.
    // Both stages use the same acknowledgement time so a later reply can
    // count toward that window without logging an interaction identifier.
    let invocation = std::env::var(INVOCATION_ID).unwrap_or_default();
    info!(target: "annie_mei_delivery", parent: None,
        release = concat!("annie-mei@", env!("CARGO_PKG_VERSION")),
        invocation_id = invocation.as_str(), command, stage, outcome, ack_at_ms, "organic_discord_delivery"
    );
}

#[cfg(test)]
impl CommandResponse {
    /// Returns `true` if this is a [`CommandResponse::Message`].
    pub fn is_message(&self) -> bool {
        matches!(self, Self::Message(_))
    }

    /// Returns `true` if this is a [`CommandResponse::Content`].
    pub fn is_content(&self) -> bool {
        matches!(self, Self::Content(_))
    }

    /// Returns `true` if this is a [`CommandResponse::Embed`].
    pub fn is_embed(&self) -> bool {
        matches!(self, Self::Embed(_))
    }

    /// Unwraps the inner text of a [`CommandResponse::Message`].
    ///
    /// # Panics
    ///
    /// Panics if the variant is not `Message`.
    pub fn unwrap_message(self) -> String {
        match self {
            Self::Message(text) => text,
            other => panic!("expected Message, got {other:?}"),
        }
    }

    /// Unwraps the inner text of a [`CommandResponse::Content`].
    ///
    /// # Panics
    ///
    /// Panics if the variant is not `Content`.
    pub fn unwrap_content(self) -> String {
        match self {
            Self::Content(text) => text,
            other => panic!("expected Content, got {other:?}"),
        }
    }

    /// Unwraps the inner embed of a [`CommandResponse::Embed`].
    ///
    /// # Panics
    ///
    /// Panics if the variant is not `Embed`.
    pub fn unwrap_embed(self) -> CreateEmbed {
        match self {
            Self::Embed(embed) => *embed,
            other => panic!("expected Embed, got {other:?}"),
        }
    }
}
