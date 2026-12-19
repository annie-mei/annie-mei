use crate::{
    models::{anilist_common::TitleVariant, media_type::MediaType, transformers::Transformers},
    utils::fuzzy::{fuzzy_matcher, fuzzy_matcher_synonyms},
};

use serde::Deserialize;
use tracing::{debug, info, instrument};

#[derive(Deserialize, Debug)]
pub struct FetchResponse<T> {
    pub data: Option<Page<T>>,
}

#[derive(Deserialize, Debug)]
pub struct Page<T> {
    #[serde(rename = "Page")]
    pub page: Option<PageData<T>>,
}
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PageData<T> {
    #[serde(rename = "media")]
    pub media_list: Option<Vec<Option<T>>>,
}

impl<T: Transformers + std::clone::Clone> FetchResponse<T> {
    #[instrument(name = "anilist.media_response.no_results", skip(self))]
    pub fn no_results(&self) -> bool {
        !self
            .data
            .as_ref()
            .and_then(|data| data.page.as_ref())
            .and_then(|page| page.media_list.as_deref())
            .is_some_and(|items| items.iter().any(Option::is_some))
    }

    /// Borrow the backing media list, filtered by the requested media type.
    ///
    /// Returns references into `self` rather than clones so callers avoid
    /// duplicating every candidate just to narrow the set.
    #[instrument(name = "anilist.media_response.filter", skip(self), fields(media_type = ?media_type))]
    pub fn filter(&self, media_type: MediaType) -> Vec<&T> {
        self.data
            .as_ref()
            .and_then(|data| data.page.as_ref())
            .and_then(|page| page.media_list.as_deref())
            .unwrap_or_default()
            .iter()
            .filter_map(Option::as_ref)
            .filter(|media| match media_type {
                MediaType::Anime => media.get_type() == "anime",
                MediaType::Manga => media.get_type() == "manga",
            })
            .collect()
    }

    pub fn fuzzy_match(
        &self,
        user_input: &str,
        media_type: MediaType,
    ) -> Option<(T, TitleVariant)> {
        if self.no_results() {
            return None;
        }

        let name = user_input.to_lowercase();
        let media_list = self.filter(media_type);
        let english_titles: Vec<String> = media_list
            .iter()
            .map(|media| media.get_english_title().unwrap_or_default().to_string())
            .collect();
        let romaji_titles: Vec<String> = media_list
            .iter()
            .map(|media| media.get_romaji_title().unwrap_or_default().to_string())
            .collect();

        let top_english_title_match = fuzzy_matcher(&name, english_titles, 0.5).unwrap_or_default();
        let top_romaji_title_match = fuzzy_matcher(&name, romaji_titles, 0.5).unwrap_or_default();

        let is_english_match_available = top_english_title_match.index != usize::MAX;
        let is_english_match_good = top_english_title_match.result.similarity >= 0.85;
        let is_romaji_match_available = top_romaji_title_match.index != usize::MAX;
        let is_romaji_match_good = top_romaji_title_match.result.similarity >= 0.85;

        let need_to_match_synonyms = !((is_english_match_available && is_english_match_good)
            || (is_romaji_match_available && is_romaji_match_good));

        debug!("English Match - {:#?}", is_english_match_available);
        debug!("Romaji Match - {:#?}", is_romaji_match_available);
        debug!("English Match Good - {:#?}", is_english_match_good);
        debug!("Romaji Match Good - {:#?}", is_romaji_match_good);
        debug!("Matching Synonyms - {:#?}", need_to_match_synonyms);

        let english_score = top_english_title_match.result.similarity;
        let romaji_score = top_romaji_title_match.result.similarity;
        // On exact ties (including the common case where both variants share
        // the same string for the same entry), prefer English. AniList lists
        // English first in its UI, so this matches user expectations and keeps
        // the prior default behaviour.
        let (top_match, top_variant) = if english_score < romaji_score {
            (top_romaji_title_match, TitleVariant::Romaji)
        } else {
            (top_english_title_match, TitleVariant::English)
        };

        if !need_to_match_synonyms {
            let matched_title = match top_variant {
                TitleVariant::English => media_list[top_match.index].get_english_title(),
                TitleVariant::Romaji => media_list[top_match.index].get_romaji_title(),
                TitleVariant::Native => media_list[top_match.index].get_native_title(),
            };
            info!(
                matched_title = ?matched_title,
                matched_variant = ?top_variant,
                match_index = top_match.index,
                "Title match selected"
            );
            Some((media_list[top_match.index].clone(), top_variant))
        } else {
            let synonyms: Vec<Vec<String>> = media_list
                .iter()
                .map(|media| {
                    media
                        .get_synonyms()
                        .map(<[String]>::to_vec)
                        .unwrap_or_default()
                })
                .collect();
            let top_synonym_match = fuzzy_matcher_synonyms(&name, synonyms).unwrap_or_default();
            if top_synonym_match.index == usize::MAX {
                match top_match.index {
                    usize::MAX => {
                        if media_list.is_empty() {
                            None
                        } else {
                            // No clean variant signal — preserve current default
                            // (Romaji as primary title) for ambiguous fallbacks.
                            Some((media_list[0].clone(), TitleVariant::Romaji))
                        }
                    }
                    _ => Some((media_list[top_match.index].clone(), top_variant)),
                }
            } else {
                info!(
                    "Synonym match says: {:#?}  at Index: {:#?}",
                    media_list[top_synonym_match.index].get_romaji_title(),
                    top_synonym_match.index
                );
                Some((
                    media_list[top_synonym_match.index].clone(),
                    TitleVariant::Romaji,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::anilist_anime::Anime;

    fn anime_response_json(english: &str, romaji: &str) -> serde_json::Value {
        serde_json::json!({
            "data": {
                "Page": {
                    "media": [{
                        "type": "ANIME",
                        "id": 1,
                        "idMal": 1,
                        "isAdult": false,
                        "title": {
                            "romaji": romaji,
                            "english": english,
                            "native": "ネイティブ"
                        },
                        "synonyms": [],
                        "season": "FALL",
                        "seasonYear": 2024,
                        "format": "TV",
                        "status": "RELEASING",
                        "episodes": null,
                        "duration": 24,
                        "genres": [],
                        "source": "MANGA",
                        "coverImage": {
                            "extraLarge": "https://example.com/cover.jpg",
                            "large": null,
                            "medium": null,
                            "color": "#000000"
                        },
                        "averageScore": 80,
                        "studios": { "edges": [], "nodes": [] },
                        "siteUrl": "https://anilist.co/anime/1",
                        "externalLinks": [],
                        "trailer": null,
                        "description": "",
                        "tags": []
                    }]
                }
            }
        })
    }

    #[test]
    fn fuzzy_match_returns_english_variant_when_user_types_english_title() {
        let payload = anime_response_json("Attack on Titan", "Shingeki no Kyojin");
        let response: FetchResponse<Anime> =
            serde_json::from_value(payload).expect("payload deserializes");

        let (_, variant) = response
            .fuzzy_match("Attack on Titan", MediaType::Anime)
            .expect("expected a match");

        assert_eq!(variant, TitleVariant::English);
    }

    #[test]
    fn fuzzy_match_returns_romaji_variant_when_user_types_romaji_title() {
        let payload = anime_response_json("Attack on Titan", "Shingeki no Kyojin");
        let response: FetchResponse<Anime> =
            serde_json::from_value(payload).expect("payload deserializes");

        let (_, variant) = response
            .fuzzy_match("Shingeki no Kyojin", MediaType::Anime)
            .expect("expected a match");

        assert_eq!(variant, TitleVariant::Romaji);
    }

    #[test]
    #[instrument]
    fn fuzzy_match_handles_empty_or_null_page_containers_without_panicking() {
        for payload in [
            serde_json::json!({ "data": null }),
            serde_json::json!({ "data": { "Page": null } }),
            serde_json::json!({ "data": { "Page": { "media": null } } }),
            serde_json::json!({ "data": { "Page": { "media": [] } } }),
            serde_json::json!({ "data": { "Page": { "media": [null] } } }),
        ] {
            let response: FetchResponse<Anime> =
                serde_json::from_value(payload).expect("payload deserializes");
            assert!(response.no_results());
            assert!(response.filter(MediaType::Anime).is_empty());
            assert!(response.fuzzy_match("frieren", MediaType::Anime).is_none());
        }
    }

    #[test]
    #[instrument]
    fn fuzzy_match_skips_null_elements_in_mixed_media_page() {
        let mut payload = anime_response_json("Attack on Titan", "Shingeki no Kyojin");
        payload["data"]["Page"]["media"]
            .as_array_mut()
            .expect("media array")
            .insert(0, serde_json::Value::Null);

        let response: FetchResponse<Anime> =
            serde_json::from_value(payload).expect("mixed null media payload deserializes");
        assert!(!response.no_results());

        let (matched, variant) = response
            .fuzzy_match("Attack on Titan", MediaType::Anime)
            .expect("expected valid media item to match despite leading null");
        assert_eq!(matched.get_english_title(), Some("Attack on Titan"));
        assert_eq!(variant, TitleVariant::English);
    }
}
