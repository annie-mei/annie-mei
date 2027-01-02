use crate::utils::requests::anilist::AniListClient;
use crate::{
    commands::latency::{SongStage, song_io_finish, song_io_start},
    models::{
        anilist_anime::Anime, mal_response::MalResponse, media_type::MediaType as Type,
        transformers::Transformers,
    },
    utils::{requests::my_anime_list, response_fetcher::fetcher as anime_fetcher},
};

use serenity::all::CommandDataOptionValue;
use tracing::{error, info, instrument};

pub enum SongFetchResult {
    Found(MalResponse),
    AnimeNotFound,
    AnimeNotFoundOnMal,
    FetchError,
}

#[instrument(name = "command.songs.fetcher", skip(client, args))]
pub async fn fetcher(client: &AniListClient, args: CommandDataOptionValue) -> SongFetchResult {
    let anime_response = anime_fetcher::<Anime>(client, Type::Anime, args).await;
    let Some((anime, _variant)) = anime_response else {
        return SongFetchResult::AnimeNotFound;
    };

    let Some(mal_id) = anime.get_mal_id() else {
        info!("Anime found on AniList but has no MAL ID");
        return SongFetchResult::AnimeNotFoundOnMal;
    };

    let started = song_io_start();
    let result = my_anime_list::send_request(mal_id).await;
    song_io_finish(SongStage::Mal, started, result.is_err());
    let mal_fetcher_response = match result {
        Ok(response) => response,
        Err(err) => {
            error!(error = %err, mal_id = mal_id, "Failed to fetch MAL data for anime");
            return SongFetchResult::FetchError;
        }
    };

    let mal_response: MalResponse = match serde_json::from_str(&mal_fetcher_response) {
        Ok(response) => response,
        Err(err) => {
            error!(error = %err, mal_id = mal_id, "Failed to deserialize MAL response");
            return SongFetchResult::FetchError;
        }
    };

    info!("Mal Response: {:#?}", mal_response);
    SongFetchResult::Found(mal_response)
}
