use crate::macos::musickit::{self, MusicKitCapabilities, SwiftApiError, SwiftCatalogCandidate};
use crate::normalize::{normalize_title, score_candidate, split_artists};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogMatch {
    pub track_id: u64,
    pub collection_id: u64,
    pub track_name: String,
    pub artist_name: String,
    pub duration_ms: u64,
    pub music_url: String,
    pub score: f64,
}

#[derive(Debug, Deserialize)]
struct ItunesResponse {
    #[serde(default)]
    results: Vec<ItunesItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItunesItem {
    #[serde(default)]
    wrapper_type: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    track_id: Option<u64>,
    collection_id: Option<u64>,
    collection_name: Option<String>,
    track_name: Option<String>,
    artist_name: Option<String>,
    track_view_url: Option<String>,
    track_time_millis: Option<u64>,
    #[serde(default)]
    is_streamable: Option<bool>,
}

pub struct CatalogResolver {
    client: reqwest::Client,
    country: String,
    cache_path: PathBuf,
    cache: HashMap<String, CatalogMatch>,
    dirty: bool,
}

impl CatalogResolver {
    pub fn new(country: String, cache_path: PathBuf) -> Self {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(6)
            .pool_idle_timeout(Duration::from_secs(120))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(4))
            .user_agent("SpotApple/0.5.1")
            .build()
            .expect("HTTP client initialization failed");

        let cache = fs::read(&cache_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HashMap<String, CatalogMatch>>(&bytes).ok())
            .unwrap_or_default();

        Self {
            client,
            country,
            cache_path,
            cache,
            dirty: false,
        }
    }

    pub fn client(&self) -> reqwest::Client {
        self.client.clone()
    }

    pub fn country(&self) -> &str {
        &self.country
    }

    /// Warms up TCP/TLS/HTTP2 connection to iTunes Search in the background so first search is fast.
    pub fn spawn_warmup(&self) {
        let client = self.client.clone();
        let country = self.country.clone();
        tokio::spawn(async move {
            let _ = client
                .get("https://itunes.apple.com/search")
                .query(&[("term", "music"), ("country", country.as_str()), ("entity", "song"), ("limit", "1")])
                .send()
                .await;
        });
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    pub fn save_cache_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        if let Some(parent) = self.cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_vec(&self.cache) {
            if fs::write(&self.cache_path, json).is_ok() {
                self.dirty = false;
            }
        }
    }

    fn id_key(country: &str, sp_track_id: &str) -> String {
        format!("{country}:id:{sp_track_id}")
    }

    fn ta_key(country: &str, title: &str, artist: &str) -> String {
        format!(
            "{country}:ta:{}|{}",
            normalize_title(title),
            split_artists(artist).first().cloned().unwrap_or_default()
        )
    }

    pub fn get_cached(
        &self,
        sp_track_id: Option<&str>,
        title: &str,
        artist: &str,
    ) -> Option<CatalogMatch> {
        if let Some(id) = sp_track_id {
            if !id.is_empty() {
                if let Some(hit) = self.cache.get(&Self::id_key(&self.country, id)) {
                    return Some(hit.clone());
                }
            }
        }
        self.cache
            .get(&Self::ta_key(&self.country, title, artist))
            .cloned()
    }

    pub fn put_cached(
        &mut self,
        sp_track_id: Option<&str>,
        title: &str,
        artist: &str,
        found: CatalogMatch,
    ) {
        if self.cache.len() > 8000 {
            self.cache.clear();
        }
        if let Some(id) = sp_track_id {
            if !id.is_empty() {
                self.cache
                    .insert(Self::id_key(&self.country, id), found.clone());
            }
        }
        self.cache
            .insert(Self::ta_key(&self.country, title, artist), found);
        self.dirty = true;
    }
}

/// Performs lock-free remote resolution against iTunes Search + Apple Music storefront search.
pub async fn resolve_remote(
    client: &reqwest::Client,
    country: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration_ms: u64,
) -> Result<Option<CatalogMatch>, String> {
    let primary_artist = split_artists(artist).into_iter().next().unwrap_or_default();
    let clean_title = normalize_title(title);

    let clean_query = if primary_artist.is_empty() || clean_title.is_empty() {
        if clean_title.is_empty() {
            format!("{title} {primary_artist}").trim().to_string()
        } else {
            clean_title.clone()
        }
    } else {
        format!("{clean_title} {primary_artist}")
    };

    let raw_query = if primary_artist.is_empty() {
        title.trim().to_string()
    } else {
        format!("{} {primary_artist}", title.trim())
    };

    // Fast path: cleaned title + primary artist (limit=25 handles crowded common titles).
    let primary_res = search_itunes(
        client,
        country,
        &clean_query,
        title,
        artist,
        album,
        duration_ms,
    )
    .await;

    let mut primary_err: Option<String> = None;
    let mut best = match primary_res {
        Ok(m) => m,
        Err(e) => {
            primary_err = Some(e);
            None
        }
    };

    if best.as_ref().is_some_and(|m| m.score >= 0.84) {
        return Ok(best);
    }

    // Fallback tier: try raw query, title-only (catches swapped co-artists / aliases),
    // and Apple Music storefront web search (catches brand-new releases & iTunes API 403 rate limits) in parallel.
    let raw_diff = !raw_query.is_empty() && raw_query.to_ascii_lowercase() != clean_query.to_ascii_lowercase();
    let title_only = if clean_title.is_empty() {
        title.trim().to_string()
    } else {
        clean_title.clone()
    };

    let raw_fut = async {
        if raw_diff && primary_err.is_none() {
            search_itunes(client, country, &raw_query, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
        } else {
            None
        }
    };
    let title_only_fut = async {
        if !primary_artist.is_empty() && !title_only.is_empty() && primary_err.is_none() {
            search_itunes(client, country, &title_only, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
        } else {
            None
        }
    };
    let web_fut = async {
        if best.as_ref().map_or(true, |m| m.score < 0.78) {
            search_apple_music_web(client, country, &clean_query, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
        } else {
            None
        }
    };

    let (r_raw, r_title, r_web) = tokio::join!(raw_fut, title_only_fut, web_fut);
    for cand in [r_raw, r_title, r_web].into_iter().flatten() {
        if best.as_ref().map_or(true, |b| cand.score > b.score) {
            best = Some(cand);
        }
    }

    let Some(found) = best else {
        if let Some(err) = primary_err {
            return Err(err);
        }
        return Ok(None);
    };
    if found.score >= 0.64 {
        return Ok(Some(found));
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayeredResolveError {
    RateLimited,
    Network(String),
}

/// Layered catalog lookup:
/// 1) Native Swift MusicKit (`MusicCatalogSearchRequest`) when entitled & enabled
/// 2) Apple Music REST API (`api.music.apple.com`) when developer token is stored in Keychain
/// 3) Existing zero-credential Rust resolver (`itunes.apple.com` + `music.apple.com` fallback)
#[allow(clippy::too_many_arguments)]
pub async fn resolve_remote_layered(
    client: &reqwest::Client,
    country: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration_ms: u64,
    caps: Option<&MusicKitCapabilities>,
    use_musickit: bool,
    use_api: bool,
    api_auth_expired: &mut bool,
) -> Result<Option<CatalogMatch>, LayeredResolveError> {
    let primary_artist = split_artists(artist).into_iter().next().unwrap_or_default();
    let clean_title = normalize_title(title);
    let clean_query = if primary_artist.is_empty() || clean_title.is_empty() {
        format!("{title} {primary_artist}").trim().to_string()
    } else {
        format!("{clean_title} {primary_artist}")
    };

    let mut best: Option<CatalogMatch> = None;

    if use_musickit && caps.is_some_and(|c| c.has_musickit_entitlement) {
        if let Ok(cands) = musickit::musickit_catalog_search(&clean_query, 15).await {
            if let Some(m) =
                pick_best_from_swift_candidates(country, cands, title, artist, album, duration_ms)
            {
                if m.score >= 0.84 {
                    return Ok(Some(m));
                }
                best = Some(m);
            }
        }
    }

    if use_api && !*api_auth_expired && caps.is_some_and(|c| c.can_use_api_catalog()) {
        match musickit::api_catalog_search(country, &clean_query, 15).await {
            Ok(cands) => {
                if let Some(m) = pick_best_from_swift_candidates(
                    country,
                    cands,
                    title,
                    artist,
                    album,
                    duration_ms,
                ) {
                    if m.score >= 0.84 {
                        return Ok(Some(m));
                    }
                    if best.as_ref().map_or(true, |b| m.score > b.score) {
                        best = Some(m);
                    }
                }
            }
            Err(SwiftApiError::AuthExpired) => {
                *api_auth_expired = true;
            }
            Err(SwiftApiError::AuthUnavailable | SwiftApiError::EntitlementMissing) => {}
            Err(_) => {}
        }
    }

    match resolve_remote(client, country, title, artist, album, duration_ms).await {
        Ok(Some(m)) => {
            if best.as_ref().map_or(true, |b| m.score > b.score) {
                best = Some(m);
            }
        }
        Ok(None) => {}
        Err(e) => {
            if best.is_none() {
                if e.contains("429") || e.contains("403") {
                    return Err(LayeredResolveError::RateLimited);
                }
                return Err(LayeredResolveError::Network(e));
            }
        }
    }

    Ok(best.filter(|m| m.score >= 0.64))
}

fn build_scored_catalog_match(
    country: &str,
    track_id: u64,
    collection_id: u64,
    track_name: String,
    artist_name: String,
    collection_name: Option<&str>,
    track_view_url: Option<String>,
    duration_ms: u64,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> CatalogMatch {
    let cc = country.to_ascii_lowercase();
    let score = score_candidate(
        sp_title,
        sp_artist,
        sp_album,
        sp_duration_ms,
        &track_name,
        &artist_name,
        collection_name,
        duration_ms,
    );
    let fallback_url = if collection_id > 0 {
        format!("music://music.apple.com/{cc}/album/{collection_id}?i={track_id}")
    } else {
        format!("music://music.apple.com/{cc}/song/{track_id}")
    };
    let music_url = track_view_url
        .and_then(|u| {
            let candidate = if let Some(rest) = u.strip_prefix("https://") {
                format!("music://{rest}")
            } else if let Some(rest) = u.strip_prefix("http://") {
                format!("music://{rest}")
            } else {
                u
            };
            if candidate.starts_with("music://music.apple.com/")
                || candidate.starts_with("music://itunes.apple.com/")
            {
                Some(candidate)
            } else {
                None
            }
        })
        .unwrap_or(fallback_url);

    CatalogMatch {
        track_id,
        collection_id,
        track_name,
        artist_name,
        duration_ms,
        music_url,
        score,
    }
}

fn extract_collection_id_from_url(url: &str) -> u64 {
    let before_query = url.split('?').next().unwrap_or(url);
    before_query
        .rsplit('/')
        .next()
        .and_then(|seg| seg.parse::<u64>().ok())
        .unwrap_or(0)
}

fn pick_best_from_swift_candidates(
    country: &str,
    items: Vec<SwiftCatalogCandidate>,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Option<CatalogMatch> {
    let mut best: Option<CatalogMatch> = None;
    for item in items {
        let Ok(track_id) = item.id.trim().parse::<u64>() else {
            continue;
        };
        let collection_id = extract_collection_id_from_url(&item.url);
        let album_opt = if item.album_title.is_empty() {
            None
        } else {
            Some(item.album_title.as_str())
        };
        let url_opt = if item.url.is_empty() {
            None
        } else {
            Some(item.url)
        };
        let cand = build_scored_catalog_match(
            country,
            track_id,
            collection_id,
            item.title,
            item.artist_name,
            album_opt,
            url_opt,
            item.duration_ms,
            sp_title,
            sp_artist,
            sp_album,
            sp_duration_ms,
        );
        if best.as_ref().map_or(true, |b| cand.score > b.score) {
            best = Some(cand);
        }
    }
    best
}

async fn search_itunes(
    client: &reqwest::Client,
    country: &str,
    term: &str,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Result<Option<CatalogMatch>, String> {
    let resp = client
        .get("https://itunes.apple.com/search")
        .query(&[
            ("term", term),
            ("country", country),
            ("media", "music"),
            ("entity", "song"),
            ("limit", "25"),
        ])
        .send()
        .await
        .map_err(|e| format!("iTunes Search request error: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("iTunes Search HTTP {}", resp.status()));
    }

    let payload: ItunesResponse = resp
        .json()
        .await
        .map_err(|e| format!("iTunes Search JSON decode error: {e}"))?;

    Ok(pick_best_from_items(
        country,
        payload.results,
        sp_title,
        sp_artist,
        sp_album,
        sp_duration_ms,
    ))
}

async fn search_apple_music_web(
    client: &reqwest::Client,
    country: &str,
    term: &str,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Result<Option<CatalogMatch>, String> {
    let cc = country.to_ascii_lowercase();
    let resp = client
        .get(format!("https://music.apple.com/{cc}/search"))
        .query(&[("term", term)])
        .send()
        .await
        .map_err(|e| format!("Apple Music web search error: {e}"))?;

    if !resp.status().is_success() {
        return Ok(None);
    }

    let html = resp
        .text()
        .await
        .map_err(|e| format!("Apple Music web body error: {e}"))?;

    let ids = extract_song_ids_from_apple_html(&html, 15);
    if ids.is_empty() {
        return Ok(None);
    }

    let id_param = ids.join(",");
    let lookup_resp = client
        .get("https://itunes.apple.com/lookup")
        .query(&[("id", id_param.as_str()), ("country", country)])
        .send()
        .await
        .map_err(|e| format!("iTunes lookup error: {e}"))?;

    if !lookup_resp.status().is_success() {
        return Ok(None);
    }

    let payload: ItunesResponse = lookup_resp
        .json()
        .await
        .map_err(|e| format!("iTunes lookup JSON error: {e}"))?;

    Ok(pick_best_from_items(
        country,
        payload.results,
        sp_title,
        sp_artist,
        sp_album,
        sp_duration_ms,
    ))
}

fn extract_song_ids_from_apple_html(html: &str, limit: usize) -> Vec<String> {
    let mut ids = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    let needle = "?i=";
    let mut pos = 0;

    while ids.len() < limit {
        let Some(rel) = html[pos..].find(needle) else {
            break;
        };
        let start = pos + rel + needle.len();
        let digits: String = html[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.len() >= 6 && seen.insert(digits.clone()) {
            ids.push(digits);
        }
        pos = start;
    }

    ids
}

fn pick_best_from_items(
    country: &str,
    items: Vec<ItunesItem>,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Option<CatalogMatch> {
    let mut best: Option<CatalogMatch> = None;

    for item in items {
        if let Some(ref w) = item.wrapper_type {
            if w != "track" {
                continue;
            }
        }
        if let Some(ref k) = item.kind {
            if k != "song" {
                continue;
            }
        }
        let (Some(track_id), Some(collection_id), Some(track_name), Some(artist_name)) = (
            item.track_id,
            item.collection_id,
            item.track_name,
            item.artist_name,
        ) else {
            continue;
        };
        if item.is_streamable == Some(false) {
            continue;
        }
        let cand_dur = item.track_time_millis.unwrap_or(0);
        let candidate = build_scored_catalog_match(
            country,
            track_id,
            collection_id,
            track_name,
            artist_name,
            item.collection_name.as_deref(),
            item.track_view_url,
            cand_dur,
            sp_title,
            sp_artist,
            sp_album,
            sp_duration_ms,
        );

        if best.as_ref().map_or(true, |b| candidate.score > b.score) {
            best = Some(candidate);
        }
    }

    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_unique_song_ids_from_html() {
        let sample = r#"{"url":"https://music.apple.com/in/album/test/123?i=6831822544"},{"url":"https://music.apple.com/in/album/test/123?i=6831822544"},{"url":"https://music.apple.com/in/album/other/999?i=1600773036"}"#;
        let ids = extract_song_ids_from_apple_html(sample, 10);
        assert_eq!(ids, vec!["6831822544", "1600773036"]);
    }

    #[test]
    fn converts_swift_candidates_and_collection_ids() {
        assert_eq!(
            extract_collection_id_from_url("https://music.apple.com/us/album/after-hours/1499378108?i=1499378615"),
            1499378108
        );
        let cand = SwiftCatalogCandidate {
            id: "1499378615".to_string(),
            title: "Blinding Lights".to_string(),
            artist_name: "The Weeknd".to_string(),
            album_title: "After Hours".to_string(),
            duration_ms: 200_000,
            url: "https://music.apple.com/us/album/after-hours/1499378108?i=1499378615".to_string(),
        };
        let best = pick_best_from_swift_candidates(
            "US",
            vec![cand],
            "Blinding Lights",
            "The Weeknd",
            Some("After Hours"),
            200_000,
        )
        .expect("should match");
        assert_eq!(best.track_id, 1499378615);
        assert_eq!(best.collection_id, 1499378108);
        assert!(best.music_url.starts_with("music://music.apple.com/"));
        assert!(best.score > 0.95);
    }
}
