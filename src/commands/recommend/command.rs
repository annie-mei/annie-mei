use crate::{
    commands::{
        context::CommandContext,
        input_validation::validate_search_term,
        latency::ReplyKind,
        recommend::queries::{fetch_recommendations_by_id, fetch_recommendations_by_search},
        response::{self, CommandResponse},
    },
    models::{
        anilist_common::TitleVariant,
        anilist_recommendation::{
            Recommendation, RecommendationMedia, RecommendationMediaResponse, RecommendedMedia,
        },
        media_response::FetchResponse as SearchResponse,
        media_type::MediaType,
        settings::TitleDisplayPreference,
        transformers::Transformers,
    },
    utils::{
        channel::is_nsfw_channel,
        fetch_by_arguments::{
            fetch_by_id, fetch_by_name_with_degradation, is_cacheable_media_search_response,
        },
        formatter::{code, linker, remove_underscores_and_titlecase, titlecase},
        privacy::configure_sentry_scope,
        redis::{check_cache, try_to_cache_response},
        requests::anilist::AniListClient,
        settings::resolve_title_display_preference,
        statics::{EMPTY_STR, NOT_FOUND_ANIME, NOT_FOUND_MANGA, NSFW_NOT_ALLOWED},
    },
};

use redis::RedisResult;
use serde_json::json;
use serenity::{
    all::{
        CommandDataOption, CommandDataOptionValue, CommandInteraction, CreateCommandOption,
        CreateEmbed, CreateEmbedFooter, EditInteractionResponse,
    },
    builder::CreateCommand,
    model::application::CommandOptionType,
};
use tokio::task;
use tracing::{error, info, instrument};

const TYPE_OPTION: &str = "type";
const SEARCH_OPTION: &str = "search";
const ANIME_TYPE: &str = "anime";
const MANGA_TYPE: &str = "manga";
const RECOMMENDATION_LIMIT: usize = 5;

pub fn register() -> CreateCommand {
    CreateCommand::new("recommend")
        .description("Find community recommendations for an anime or manga")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                TYPE_OPTION,
                "Choose whether the source title is anime or manga",
            )
            .add_string_choice("Anime", ANIME_TYPE)
            .add_string_choice("Manga", MANGA_TYPE)
            .required(true),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::String,
                SEARCH_OPTION,
                "AniList ID or search term",
            )
            .required(true),
        )
}

#[instrument(name = "command.recommend.parse_options", skip(options))]
fn parse_recommend_options(options: &[CommandDataOption]) -> Option<(MediaType, String)> {
    let media_type = options
        .iter()
        .find(|option| option.name == TYPE_OPTION)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(value) => match value.as_str() {
                ANIME_TYPE => Some(MediaType::Anime),
                MANGA_TYPE => Some(MediaType::Manga),
                _ => None,
            },
            _ => None,
        })?;

    let search_term = options
        .iter()
        .find(|option| option.name == SEARCH_OPTION)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(search_term) => Some(search_term.clone()),
            _ => None,
        })?;

    Some((media_type, search_term))
}

pub fn handle_recommend(
    media: Option<RecommendationMedia>,
    media_type: MediaType,
    title_variant: Option<TitleVariant>,
    title_preference: TitleDisplayPreference,
    allow_adult_media: bool,
) -> CommandResponse {
    let Some(media) = media else {
        return CommandResponse::Content(not_found_message(&media_type).to_string());
    };

    if media.is_adult() && !allow_adult_media {
        return CommandResponse::Content(NSFW_NOT_ALLOWED.to_string());
    }

    let recommendations = media
        .recommendations()
        .filter_map(|recommendation| {
            let recommended_media = recommendation.recommended_media()?;
            if recommended_media.is_adult() && !allow_adult_media {
                return None;
            }
            Some((recommendation, recommended_media))
        })
        .take(RECOMMENDATION_LIMIT)
        .collect::<Vec<_>>();

    if recommendations.is_empty() {
        return CommandResponse::Content(format!(
            "I couldn't find community recommendations for {} yet.",
            media.transform_preferred_title(title_variant, title_preference)
        ));
    }

    CommandResponse::Embed(Box::new(recommendations_embed(
        &media,
        &recommendations,
        title_variant,
        title_preference,
    )))
}

#[instrument(name = "command.recommend.run", skip(ctx, interaction))]
pub async fn run(ctx: &CommandContext, interaction: &mut CommandInteraction) {
    let _ = response::defer(&ctx.http, interaction, false).await;

    let Some((media_type, search_term)) = parse_recommend_options(&interaction.data.options) else {
        let builder = EditInteractionResponse::new().content(
            "Choose anime or manga, then tell me what to recommend from with `search:<name or AniList ID>`.",
        );
        let _ = response::edit(&ctx.http, interaction, builder, ReplyKind::Rejected).await;
        return;
    };

    if let Err(err) = validate_search_term(&search_term) {
        let builder = EditInteractionResponse::new().content(format!(
            "I couldn't use that search: {err}. Try a title or AniList ID."
        ));
        let _ = response::edit(&ctx.http, interaction, builder, ReplyKind::Rejected).await;
        return;
    }

    configure_sentry_scope(
        "Recommend",
        interaction.user.id.get(),
        Some(json!({
            "type": media_type.as_ref(),
            "search": search_term,
        })),
    );

    info!(
        media_type = ?media_type,
        "Got command 'recommend' with search_term: {search_term}"
    );

    let (fetch_result, title_preference) = tokio::join!(
        fetch_recommendation_media(&ctx.anilist, &search_term, media_type.clone()),
        resolve_title_display_preference(ctx, interaction.user.id, interaction.guild_id),
    );
    let (media, title_variant) = match fetch_result {
        Some((media, variant)) => (Some(media), Some(variant)),
        None => (None, None),
    };
    let allow_adult_media =
        is_nsfw_channel(ctx, interaction.channel_id, interaction.guild_id).await;
    let rejected = !allow_adult_media && media.as_ref().is_some_and(RecommendationMedia::is_adult);
    let response = handle_recommend(
        media,
        media_type,
        title_variant,
        title_preference,
        allow_adult_media,
    );

    let kind = if rejected {
        ReplyKind::Rejected
    } else {
        response.lookup_reply_kind()
    };
    let builder = match response {
        CommandResponse::Content(text) | CommandResponse::Message(text) => {
            EditInteractionResponse::new().content(text)
        }
        CommandResponse::Embed(embed) => EditInteractionResponse::new().embed(*embed),
    };
    let _ = response::edit(&ctx.http, interaction, builder, kind).await;
}

#[instrument(name = "command.recommend.fetch", skip(client, search_term), fields(media_type = ?media_type, search_len = search_term.len()))]
async fn fetch_recommendation_media(
    client: &AniListClient,
    search_term: &str,
    media_type: MediaType,
) -> Option<(RecommendationMedia, TitleVariant)> {
    match search_term.parse::<u32>() {
        Ok(id) => fetch_recommendation_media_by_id(client, id, media_type).await,
        Err(_) => fetch_recommendation_media_by_search(client, search_term, media_type).await,
    }
}

#[instrument(name = "command.recommend.fetch_by_id", skip(client), fields(media_type = ?media_type, id = id))]
async fn fetch_recommendation_media_by_id(
    client: &AniListClient,
    id: u32,
    media_type: MediaType,
) -> Option<(RecommendationMedia, TitleVariant)> {
    let query = fetch_recommendations_by_id(anilist_type(&media_type));
    let fetched_data = match fetch_by_id(client, query, id).await {
        Ok(data) => data,
        Err(err) => {
            error!(error = %err, id = id, "Failed to fetch AniList recommendations by id");
            return None;
        }
    };
    let response: RecommendationMediaResponse = match serde_json::from_str(&fetched_data) {
        Ok(response) => response,
        Err(err) => {
            error!(error = %err, "Failed to deserialize AniList recommendation id response");
            return None;
        }
    };

    response
        .data
        .and_then(|data| data.media)
        .map(|media| (media, TitleVariant::Romaji))
}

#[instrument(name = "command.recommend.fetch_by_search", skip(client, search_term), fields(media_type = ?media_type, search_len = search_term.len()))]
async fn fetch_recommendation_media_by_search(
    client: &AniListClient,
    search_term: &str,
    media_type: MediaType,
) -> Option<(RecommendationMedia, TitleVariant)> {
    let query = fetch_recommendations_by_search(anilist_type(&media_type));
    let cache_key = recommendation_cache_key(&media_type, search_term);
    let cache_key_for_lookup = cache_key.clone();

    let fetched_data = match task::spawn_blocking(move || {
        read_cached_recommendation_response(cache_key_for_lookup)
    })
    .await
    {
        Ok(Ok(cached_value)) => {
            info!("Cache hit for {:#?}", cache_key);
            cached_value
        }
        Ok(Err(err)) => {
            info!("Cache miss for {:#?} with error {:#?}", cache_key, err);
            fetch_recommendations_from_network_and_cache(
                client,
                query,
                search_term.to_string(),
                cache_key,
                media_type.clone(),
            )
            .await?
        }
        Err(err) => {
            error!(error = %err, "Failed to read AniList recommendation cache");
            fetch_recommendations_from_network_and_cache(
                client,
                query,
                search_term.to_string(),
                cache_key,
                media_type.clone(),
            )
            .await?
        }
    };
    let response: SearchResponse<RecommendationMedia> = match serde_json::from_str(&fetched_data) {
        Ok(response) => response,
        Err(err) => {
            error!(error = %err, "Failed to deserialize AniList recommendation search response");
            return None;
        }
    };

    response.fuzzy_match(search_term, media_type)
}

#[instrument(
    name = "command.recommend.fetch_from_network_and_cache",
    skip(client, query, search_term),
    fields(cache_key = %cache_key, media_type = ?media_type, lookup_len = search_term.len())
)]
async fn fetch_recommendations_from_network_and_cache(
    client: &AniListClient,
    query: String,
    search_term: String,
    cache_key: String,
    media_type: MediaType,
) -> Option<String> {
    fetch_recommendations_from_network_and_cache_with_writer(
        client,
        query,
        search_term,
        cache_key,
        media_type,
        write_cached_recommendation_response_async,
    )
    .await
}

#[instrument(
    name = "command.recommend.fetch_from_network_and_cache_with_writer",
    skip(client, query, search_term, write_cache),
    fields(cache_key = %cache_key, media_type = ?media_type, lookup_len = search_term.len())
)]
async fn fetch_recommendations_from_network_and_cache_with_writer<W, Fut>(
    client: &AniListClient,
    query: String,
    search_term: String,
    cache_key: String,
    media_type: MediaType,
    write_cache: W,
) -> Option<String>
where
    W: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (response, degraded) =
        match fetch_by_name_with_degradation(client, query, search_term).await {
            Ok(data) => data,
            Err(err) => {
                error!(error = %err, "Failed to fetch AniList recommendations by search");
                return None;
            }
        };

    if !degraded && is_cacheable_media_search_response(&response, media_type) {
        write_cache(cache_key, response.clone()).await;
    } else {
        info!(
            cache_key = %cache_key,
            "Skipping Redis cache write for empty or uncacheable AniList recommendation search response"
        );
    }

    Some(response)
}

#[instrument(
    name = "command.recommend.write_cache_async",
    skip(cache_key, response),
    fields(cache_key = %cache_key)
)]
async fn write_cached_recommendation_response_async(cache_key: String, response: String) {
    let cache_key_for_write = cache_key.clone();
    if let Err(err) = task::spawn_blocking(move || {
        write_cached_recommendation_response(cache_key_for_write, response)
    })
    .await
    {
        error!(error = %err, cache_key = %cache_key, "Failed to cache AniList recommendation response");
    }
}

#[instrument(name = "command.recommend.read_cache_blocking", skip(cache_key), fields(cache_key = %cache_key))]
fn read_cached_recommendation_response(cache_key: String) -> RedisResult<String> {
    check_cache(&cache_key)
}

#[instrument(name = "command.recommend.write_cache_blocking", skip(cache_key, response), fields(cache_key = %cache_key))]
fn write_cached_recommendation_response(cache_key: String, response: String) {
    try_to_cache_response(&cache_key, &response)
}

#[instrument]
fn recommendation_cache_key(media_type: &MediaType, search_term: &str) -> String {
    format!("recommendation:{}:{search_term}", media_type.as_ref())
}

#[instrument(skip(media, recommendations))]
fn recommendations_embed(
    media: &RecommendationMedia,
    recommendations: &[(&Recommendation, &RecommendedMedia)],
    title_variant: Option<TitleVariant>,
    title_preference: TitleDisplayPreference,
) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .color(media.transform_color())
        .title(format!(
            "Recommendations for {}",
            media.transform_preferred_title(title_variant, title_preference)
        ))
        .url(media.transform_anilist())
        .footer(CreateEmbedFooter::new(format!(
            "Recommendations from AniList community ratings • {}",
            titlecase(media.get_type())
        )));

    let thumbnail = media.transform_thumbnail();
    if !thumbnail.is_empty() {
        embed = embed.thumbnail(thumbnail);
    }

    for (index, (recommendation, recommended_media)) in recommendations.iter().enumerate() {
        embed = embed.field(
            format!(
                "{}. {}",
                index + 1,
                recommended_media.display_title(title_variant, title_preference)
            ),
            format_recommendation(recommendation, recommended_media),
            false,
        );
    }

    embed
}

#[instrument(skip(recommendation, recommended_media))]
fn format_recommendation(
    recommendation: &Recommendation,
    recommended_media: &RecommendedMedia,
) -> String {
    let genres = recommended_media
        .genres()
        .iter()
        .take(3)
        .map(|genre| code(&titlecase(genre)))
        .collect::<Vec<_>>()
        .join(" - ");

    let mut summary_parts = vec![
        linker("AniList", recommended_media.site_url()),
        titlecase(recommended_media.media_type()),
    ];

    let descriptor = format_media_descriptor(recommended_media);
    if !descriptor.is_empty() && descriptor != EMPTY_STR {
        summary_parts.push(descriptor);
    }

    if let Some(score) = recommended_media.average_score() {
        summary_parts.push(format!("Audience score: {score}/100"));
    }

    let mut lines = vec![summary_parts.join(" • ")];

    if let Some(rating) = recommendation.rating() {
        lines.push(format_recommendation_rating(rating));
    }

    if !genres.is_empty() {
        lines.push(format!("Genres: {genres}"));
    }

    lines.join("\n")
}

#[instrument]
fn format_recommendation_rating(rating: i32) -> String {
    match rating {
        rating if rating > 0 => format!("Community score: +{rating}"),
        0 => "Community pick: AniList users are split on this recommendation".to_string(),
        rating => format!("Community score: {rating}"),
    }
}

#[instrument(skip(recommended_media))]
fn format_media_descriptor(recommended_media: &RecommendedMedia) -> String {
    let format = recommended_media.format_text();
    let status = recommended_media.status_text();

    match (format, status) {
        (EMPTY_STR, EMPTY_STR) => EMPTY_STR.to_string(),
        (EMPTY_STR, status) => remove_underscores_and_titlecase(status),
        (format, EMPTY_STR) => remove_underscores_and_titlecase(format),
        (format, status) => format!(
            "{} / {}",
            remove_underscores_and_titlecase(format),
            remove_underscores_and_titlecase(status)
        ),
    }
}

#[instrument]
fn not_found_message(media_type: &MediaType) -> &'static str {
    match media_type {
        MediaType::Anime => NOT_FOUND_ANIME,
        MediaType::Manga => NOT_FOUND_MANGA,
    }
}

#[instrument]
fn anilist_type(media_type: &MediaType) -> &'static str {
    match media_type {
        MediaType::Anime => "ANIME",
        MediaType::Manga => "MANGA",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_media(is_adult: bool, recommendation_is_adult: bool) -> RecommendationMedia {
        serde_json::from_value(serde_json::json!({
            "type": "ANIME",
            "id": 1,
            "isAdult": is_adult,
            "title": {
                "romaji": "Cowboy Bebop",
                "english": "Cowboy Bebop",
                "native": "カウボーイビバップ"
            },
            "synonyms": [],
            "format": "TV",
            "status": "FINISHED",
            "genres": ["Action"],
            "coverImage": {
                "extraLarge": "https://example.com/base.jpg",
                "large": null,
                "medium": null,
                "color": "#abcdef"
            },
            "averageScore": 86,
            "siteUrl": "https://anilist.co/anime/1",
            "recommendations": {
                "nodes": [{
                    "rating": 42,
                    "mediaRecommendation": {
                        "type": "ANIME",
                        "id": 205,
                        "isAdult": recommendation_is_adult,
                        "title": {
                            "romaji": "Samurai Champloo",
                            "english": "Samurai Champloo",
                            "native": "サムライチャンプルー"
                        },
                        "format": "TV",
                        "status": "FINISHED",
                        "genres": ["Action", "Adventure"],
                        "coverImage": {
                            "extraLarge": "https://example.com/recommendation.jpg",
                            "large": null,
                            "medium": null,
                            "color": "#123456"
                        },
                        "averageScore": 84,
                        "siteUrl": "https://anilist.co/anime/205"
                    }
                }]
            }
        }))
        .expect("sample recommendation media should deserialize")
    }

    fn sample_media_without_recommendations() -> RecommendationMedia {
        serde_json::from_value(serde_json::json!({
            "type": "MANGA",
            "id": 2,
            "isAdult": false,
            "title": {
                "romaji": "Yotsuba To!",
                "english": "Yotsuba&!",
                "native": "よつばと!"
            },
            "synonyms": [],
            "format": "MANGA",
            "status": "RELEASING",
            "genres": ["Comedy"],
            "coverImage": {
                "extraLarge": "https://example.com/base.jpg",
                "large": null,
                "medium": null,
                "color": "#abcdef"
            },
            "averageScore": 86,
            "siteUrl": "https://anilist.co/manga/2",
            "recommendations": { "nodes": [] }
        }))
        .expect("sample recommendation media should deserialize")
    }

    #[test]
    fn not_found_returns_type_specific_message() {
        let response = handle_recommend(
            None,
            MediaType::Manga,
            None,
            TitleDisplayPreference::Matched,
            true,
        );

        assert!(response.is_content());
        assert_eq!(response.unwrap_content(), NOT_FOUND_MANGA);
    }

    #[test]
    fn adult_base_media_is_blocked_when_adult_content_is_not_allowed() {
        let response = handle_recommend(
            Some(sample_media(true, false)),
            MediaType::Anime,
            None,
            TitleDisplayPreference::Matched,
            false,
        );

        assert!(response.is_content());
        assert_eq!(response.unwrap_content(), NSFW_NOT_ALLOWED);
    }

    #[test]
    fn adult_recommendations_are_filtered_when_adult_content_is_not_allowed() {
        let response = handle_recommend(
            Some(sample_media(false, true)),
            MediaType::Anime,
            None,
            TitleDisplayPreference::Matched,
            false,
        );

        assert!(response.is_content());
        assert!(
            response
                .unwrap_content()
                .contains("I couldn't find community recommendations")
        );
    }

    #[test]
    fn no_recommendations_returns_content_message() {
        let response = handle_recommend(
            Some(sample_media_without_recommendations()),
            MediaType::Manga,
            Some(TitleVariant::English),
            TitleDisplayPreference::Matched,
            true,
        );

        assert!(response.is_content());
        assert_eq!(
            response.unwrap_content(),
            "I couldn't find community recommendations for Yotsuba&! yet."
        );
    }

    #[test]
    fn successful_recommendations_return_embed() {
        let response = handle_recommend(
            Some(sample_media(false, false)),
            MediaType::Anime,
            Some(TitleVariant::English),
            TitleDisplayPreference::Matched,
            false,
        );

        assert!(response.is_embed());
        let embed = response.unwrap_embed();
        let value = serde_json::to_value(&embed).expect("embed serializes");
        assert_eq!(value["title"], "Recommendations for Cowboy Bebop");
        assert_eq!(value["fields"][0]["name"], "1. Samurai Champloo");
        assert!(
            value["fields"][0]["value"]
                .as_str()
                .unwrap()
                .contains("Community score: +42")
        );
    }

    #[test]
    fn recommendations_omit_missing_optional_details() {
        let media = sample_media(false, false);
        let recommendation: Recommendation = serde_json::from_value(serde_json::json!({
            "rating": null,
            "mediaRecommendation": {
                "type": "ANIME",
                "isAdult": false,
                "title": {
                    "romaji": "Mystery Show",
                    "english": null,
                    "native": null
                },
                "format": null,
                "status": null,
                "genres": [],
                "coverImage": {
                    "extraLarge": null,
                    "large": null,
                    "medium": null,
                    "color": null
                },
                "averageScore": null,
                "siteUrl": "https://anilist.co/anime/999"
            }
        }))
        .expect("recommendation should deserialize");
        let recommended_media = recommendation
            .recommended_media()
            .expect("recommended media should exist");

        let embed = recommendations_embed(
            &media,
            &[(&recommendation, recommended_media)],
            None,
            TitleDisplayPreference::Matched,
        );

        let value = serde_json::to_value(&embed).expect("embed serializes");
        let field = value["fields"][0]["value"].as_str().unwrap();
        assert!(!field.contains("Audience score"));
        assert!(!field.contains("Community pick"));
        assert!(!field.contains("Genres:"));
    }

    #[test]
    fn recommendation_rating_copy_handles_non_positive_scores() {
        assert_eq!(
            format_recommendation_rating(0),
            "Community pick: AniList users are split on this recommendation"
        );
        assert_eq!(format_recommendation_rating(-3), "Community score: -3");
    }

    #[test]
    fn recommendations_use_configured_title_preference() {
        let response = handle_recommend(
            Some(sample_media(false, false)),
            MediaType::Anime,
            Some(TitleVariant::English),
            TitleDisplayPreference::Native,
            false,
        );

        assert!(response.is_embed());
        let embed = response.unwrap_embed();
        let value = serde_json::to_value(&embed).expect("embed serializes");
        assert_eq!(value["title"], "Recommendations for カウボーイビバップ");
        assert_eq!(value["fields"][0]["name"], "1. サムライチャンプルー");
    }

    #[instrument(name = "command.recommend.test.spawn_mock_anilist", skip(body))]
    async fn spawn_mock_anilist(
        body: &'static str,
    ) -> (AniListClient, tokio::task::JoinHandle<()>) {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock AniList server");
        let address = listener.local_addr().expect("read mock AniList address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept mock AniList request");
            let mut request_buf = [0_u8; 4096];
            let _ = socket.read(&mut request_buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write mock AniList response");
        });

        let client = AniListClient::new(
            format!("http://{address}/graphql")
                .parse()
                .expect("valid mock URL"),
            std::time::Duration::from_secs(2),
        )
        .expect("create mock AniList client");

        (client, server)
    }

    #[tokio::test]
    #[instrument]
    async fn recommendation_search_caches_non_empty_response() {
        let payload = r#"{"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writes_for_closure = std::sync::Arc::clone(&writes);

        let result = fetch_recommendations_from_network_and_cache_with_writer(
            &client,
            fetch_recommendations_by_search("ANIME"),
            "Cowboy Bebop".to_string(),
            recommendation_cache_key(&MediaType::Anime, "Cowboy Bebop"),
            MediaType::Anime,
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert_eq!(
            *writes.lock().expect("lock writes"),
            vec![(
                "recommendation:Anime:Cowboy Bebop".to_string(),
                payload.to_string()
            )]
        );
    }

    #[tokio::test]
    #[instrument]
    async fn recommendation_search_skips_caching_empty_response() {
        let payload = r#"{"data":{"Page":{"media":[]}}}"#;
        let (client, server) = spawn_mock_anilist(payload).await;
        let writes: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writes_for_closure = std::sync::Arc::clone(&writes);

        let result = fetch_recommendations_from_network_and_cache_with_writer(
            &client,
            fetch_recommendations_by_search("ANIME"),
            "Cowboy Bebop".to_string(),
            recommendation_cache_key(&MediaType::Anime, "Cowboy Bebop"),
            MediaType::Anime,
            move |key, response| async move {
                writes_for_closure
                    .lock()
                    .expect("lock writes")
                    .push((key, response));
            },
        )
        .await;

        server.await.expect("mock AniList task finishes");
        assert_eq!(result.as_deref(), Some(payload));
        assert!(writes.lock().expect("lock writes").is_empty());
    }
}
