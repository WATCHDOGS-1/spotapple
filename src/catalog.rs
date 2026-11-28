use crate::macos::musickit::{self, MusicKitCapabilities, SwiftApiError, SwiftCatalogCandidate};
use crate::normalize::{normalize_title, score_candidate, split_artists};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::RwLock;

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

#[derive(Debug, Clone)]
struct CandidateMeta {
    track_id: u64,
    collection_id: u64,
    track_name: String,
    artist_name: String,
    album_name: Option<String>,
    duration_ms: u64,
    web_url: Option<String>,
}

pub type AmpTokenCache = Arc<RwLock<Option<String>>>;

static GLOBAL_AMP_TOKEN: OnceLock<AmpTokenCache> = OnceLock::new();

fn shared_amp_token() -> &'static AmpTokenCache {
    GLOBAL_AMP_TOKEN.get_or_init(|| Arc::new(RwLock::new(None)))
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
            .user_agent("SpotApple/1.0.0")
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

    /// Warms up public AMP bearer token + HTTP/2 connection pools in the background so first search is fast.
    pub fn spawn_warmup(&self) {
        let client = self.client.clone();
        let country = self.country.clone();
        let amp_token = Arc::clone(shared_amp_token());
        tokio::spawn(async move {
            let amp_fut = async {
                if let Some(tok) = get_or_fetch_amp_token(&client, &amp_token, false).await {
                    let cc = country.to_ascii_lowercase();
                    let _ = client
                        .get(format!("https://amp-api.music.apple.com/v1/catalog/{cc}/search"))
                        .query(&[("term", "music"), ("types", "songs"), ("limit", "1"), ("l", "en-US")])
                        .bearer_auth(&tok)
                        .header("Origin", "https://music.apple.com")
                        .header("Referer", "https://music.apple.com/")
                        .send()
                        .await;
                }
            };
            let itunes_fut = client
                .get("https://itunes.apple.com/search")
                .query(&[("term", "music"), ("country", country.as_str()), ("entity", "song"), ("limit", "1")])
                .send();
            let _ = tokio::join!(amp_fut, itunes_fut);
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

/// Performs lock-free remote resolution against AMP API, iTunes Search, and Apple Music storefront SSR JSON.
pub async fn resolve_remote(
    client: &reqwest::Client,
    country: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration_ms: u64,
) -> Result<Option<CatalogMatch>, String> {
    let amp_token = shared_amp_token();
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

    // Fast path: single-hop amp-api catalog search (~6.5 KB JSON, no lookup round-trip).
    let amp_res = search_amp_api(
        client,
        amp_token,
        country,
        &clean_query,
        title,
        artist,
        album,
        duration_ms,
    )
    .await;

    let mut amp_err: Option<String> = None;
    let mut best = match amp_res {
        Ok(m) => m,
        Err(e) => {
            amp_err = Some(e);
            None
        }
    };

    if best.as_ref().is_some_and(|m| m.score >= 0.84) {
        return Ok(best);
    }

    // Fallback tier: try iTunes Search, alternate queries, and Apple Music storefront SSR JSON in parallel.
    let raw_diff = !raw_query.is_empty()
        && raw_query.to_ascii_lowercase() != clean_query.to_ascii_lowercase();
    let title_only = if clean_title.is_empty() {
        title.trim().to_string()
    } else {
        clean_title.clone()
    };

    let amp_ok = amp_err.is_none();
    let itunes_clean_fut = async {
        search_itunes(client, country, &clean_query, title, artist, album, duration_ms).await
    };
    let raw_fut = async {
        if !raw_diff {
            return None;
        }
        if amp_ok {
            search_amp_api(client, amp_token, country, &raw_query, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
        } else {
            search_itunes(client, country, &raw_query, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
        }
    };
    let title_only_fut = async {
        if primary_artist.is_empty() || title_only.is_empty() {
            return None;
        }
        if amp_ok {
            search_amp_api(client, amp_token, country, &title_only, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
        } else {
            search_itunes(client, country, &title_only, title, artist, album, duration_ms)
                .await
                .ok()
                .flatten()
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

    let (r_itunes_clean, r_raw, r_title, r_web) =
        tokio::join!(itunes_clean_fut, raw_fut, title_only_fut, web_fut);

    let mut fallback_err: Option<String> = None;
    let itunes_hit = match r_itunes_clean {
        Ok(m) => m,
        Err(e) => {
            fallback_err = Some(e);
            None
        }
    };

    for cand in [itunes_hit, r_raw, r_title, r_web].into_iter().flatten() {
        if best.as_ref().map_or(true, |b| cand.score > b.score) {
            best = Some(cand);
        }
    }

    let Some(found) = best else {
        if let Some(err) = fallback_err.or(amp_err) {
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
    let without_query = url.split('?').next().unwrap_or(url);
    for seg in without_query.rsplit('/') {
        let trimmed = seg.strip_prefix("id").unwrap_or(seg);
        if trimmed.len() >= 5 && trimmed.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(id) = trimmed.parse::<u64>() {
                return id;
            }
        }
    }
    0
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

fn extract_bundle_path_from_html(html: &str) -> Option<&str> {
    let mut pos = 0;
    while let Some(rel) = html[pos..].find("/assets/index") {
        let start = pos + rel;
        let rest = &html[start..];
        let end = rest
            .find(|c: char| matches!(c, '"' | '\'' | ' ' | '>' | '<' | '\\'))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];
        if candidate.ends_with(".js") {
            return Some(candidate);
        }
        pos = start + "/assets/index".len();
    }
    None
}

fn is_jwt_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn extract_jwt_from_js(js: &str) -> Option<String> {
    let bytes = js.as_bytes();
    let mut pos = 0;
    while let Some(rel) = js[pos..].find("eyJ") {
        let start = pos + rel;
        let mut i = start;
        while i < bytes.len() && is_jwt_char(bytes[i]) {
            i += 1;
        }
        let seg1_len = i - start;
        if seg1_len >= 12 && i < bytes.len() && bytes[i] == b'.' && js[i + 1..].starts_with("eyJ") {
            i += 1;
            let s2 = i;
            while i < bytes.len() && is_jwt_char(bytes[i]) {
                i += 1;
            }
            let seg2_len = i - s2;
            if seg2_len >= 16 && i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                let s3 = i;
                while i < bytes.len() && is_jwt_char(bytes[i]) {
                    i += 1;
                }
                if i - s3 >= 24 {
                    return Some(js[start..i].to_string());
                }
            }
        }
        pos = start + 3;
    }
    None
}

async fn get_or_fetch_amp_token(
    client: &reqwest::Client,
    cache: &AmpTokenCache,
    force_refresh: bool,
) -> Option<String> {
    if !force_refresh {
        if let Some(tok) = cache.read().await.clone() {
            return Some(tok);
        }
    }

    let html = client
        .get("https://music.apple.com/us/browse")
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let bundle_path = extract_bundle_path_from_html(&html)?;
    let bundle_url = format!("https://music.apple.com{bundle_path}");
    let js = client.get(&bundle_url).send().await.ok()?.text().await.ok()?;
    let tok = extract_jwt_from_js(&js)?;
    *cache.write().await = Some(tok.clone());
    Some(tok)
}

async fn search_amp_api(
    client: &reqwest::Client,
    amp_token: &AmpTokenCache,
    country: &str,
    term: &str,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Result<Option<CatalogMatch>, String> {
    let cc = country.to_ascii_lowercase();
    let mut token = get_or_fetch_amp_token(client, amp_token, false)
        .await
        .ok_or_else(|| "Could not obtain public Apple Music web token".to_string())?;

    for attempt in 0..2 {
        let resp = client
            .get(format!("https://amp-api.music.apple.com/v1/catalog/{cc}/search"))
            .query(&[("term", term), ("types", "songs"), ("limit", "15"), ("l", "en-US")])
            .bearer_auth(&token)
            .header("Origin", "https://music.apple.com")
            .header("Referer", "https://music.apple.com/")
            .send()
            .await
            .map_err(|e| format!("AMP API request error: {e}"))?;

        if (resp.status().as_u16() == 401 || resp.status().as_u16() == 403) && attempt == 0 {
            if let Some(fresh) = get_or_fetch_amp_token(client, amp_token, true).await {
                token = fresh;
                continue;
            }
        }
        if !resp.status().is_success() {
            return Err(format!("AMP API HTTP {}", resp.status()));
        }

        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("AMP API JSON decode error: {e}"))?;
        let candidates = parse_amp_api_candidates(&body);
        return Ok(pick_best_from_candidates(
            country,
            candidates,
            sp_title,
            sp_artist,
            sp_album,
            sp_duration_ms,
        ));
    }

    Ok(None)
}

fn parse_amp_api_candidates(body: &Value) -> Vec<CandidateMeta> {
    let mut out = Vec::new();
    let Some(items) = body
        .pointer("/results/songs/data")
        .and_then(|v| v.as_array())
    else {
        return out;
    };

    for item in items {
        let Some(track_id) = item
            .get("id")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        let Some(attrs) = item.get("attributes") else {
            continue;
        };
        let Some(track_name) = attrs.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(artist_name) = attrs.get("artistName").and_then(|v| v.as_str()) else {
            continue;
        };
        let web_url = attrs.get("url").and_then(|v| v.as_str()).map(str::to_string);
        let collection_id = web_url
            .as_deref()
            .map(extract_collection_id_from_url)
            .unwrap_or(0);
        let album_name = attrs
            .get("albumName")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let duration_ms = attrs
            .get("durationInMillis")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        out.push(CandidateMeta {
            track_id,
            collection_id,
            track_name: track_name.to_string(),
            artist_name: artist_name.to_string(),
            album_name,
            duration_ms,
            web_url,
        });
    }
    out
}

fn collect_ssr_song_nodes(node: &Value, seen: &mut HashSet<u64>, out: &mut Vec<CandidateMeta>) {
    if out.len() >= 25 {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(cd) = map.get("contentDescriptor").and_then(|v| v.as_object()) {
                if cd.get("kind").and_then(|v| v.as_str()) == Some("song") {
                    let track_id = cd
                        .get("identifiers")
                        .and_then(|v| v.get("storeAdamID"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<u64>().ok());
                    let title = map.get("title").and_then(|v| v.as_str());
                    let web_url = cd.get("url").and_then(|v| v.as_str());
                    if let (Some(track_id), Some(title), Some(web_url)) = (track_id, title, web_url) {
                        let artist_from_links = map
                            .get("subtitleLinks")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.get("title").and_then(|t| t.as_str()))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_default();
                        let artist = if !artist_from_links.is_empty() {
                            artist_from_links
                        } else if let Some(sub) = map.get("subtitle").and_then(|v| v.as_str()) {
                            let clean = sub
                                .split('\u{00b7}')
                                .last()
                                .unwrap_or(sub)
                                .trim_matches(|c: char| c.is_whitespace() || c == '\u{202f}');
                            clean.to_string()
                        } else {
                            String::new()
                        };

                        if !artist.is_empty() && seen.insert(track_id) {
                            let duration_ms = map
                                .get("duration")
                                .and_then(|v| v.as_u64())
                                .map(|d| if d < 2_000 { d * 1000 } else { d })
                                .unwrap_or(0);
                            out.push(CandidateMeta {
                                track_id,
                                collection_id: extract_collection_id_from_url(web_url),
                                track_name: title.to_string(),
                                artist_name: artist,
                                album_name: None,
                                duration_ms,
                                web_url: Some(web_url.to_string()),
                            });
                        }
                    }
                }
            }
            for v in map.values() {
                collect_ssr_song_nodes(v, seen, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_ssr_song_nodes(v, seen, out);
            }
        }
        _ => {}
    }
}

fn parse_serialized_server_data_candidates(html: &str) -> Vec<CandidateMeta> {
    let id_pos = html
        .find(r#"id="serialized-server-data""#)
        .or_else(|| html.find("id='serialized-server-data'"));
    let Some(id_pos) = id_pos else {
        return Vec::new();
    };
    let Some(gt_rel) = html[id_pos..].find('>') else {
        return Vec::new();
    };
    let json_start = id_pos + gt_rel + 1;
    let Some(end_rel) = html[json_start..].find("</script>") else {
        return Vec::new();
    };
    let raw_json = html[json_start..json_start + end_rel].trim();
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    collect_ssr_song_nodes(&val, &mut seen, &mut out);
    out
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

    Ok(pick_best_from_itunes_items(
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

    // Fast SSR path: parse embedded serialized-server-data directly without a second iTunes lookup hop.
    let ssr_candidates = parse_serialized_server_data_candidates(&html);
    if !ssr_candidates.is_empty() {
        if let Some(best) = pick_best_from_candidates(
            country,
            ssr_candidates,
            sp_title,
            sp_artist,
            sp_album,
            sp_duration_ms,
        ) {
            if best.score >= 0.72 {
                return Ok(Some(best));
            }
        }
    }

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

    Ok(pick_best_from_itunes_items(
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

fn pick_best_from_itunes_items(
    country: &str,
    items: Vec<ItunesItem>,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Option<CatalogMatch> {
    let candidates = items
        .into_iter()
        .filter_map(|item| {
            if let Some(ref w) = item.wrapper_type {
                if w != "track" {
                    return None;
                }
            }
            if let Some(ref k) = item.kind {
                if k != "song" {
                    return None;
                }
            }
            if item.is_streamable == Some(false) {
                return None;
            }
            Some(CandidateMeta {
                track_id: item.track_id?,
                collection_id: item.collection_id?,
                track_name: item.track_name?,
                artist_name: item.artist_name?,
                album_name: item.collection_name,
                duration_ms: item.track_time_millis.unwrap_or(0),
                web_url: item.track_view_url,
            })
        })
        .collect();

    pick_best_from_candidates(
        country,
        candidates,
        sp_title,
        sp_artist,
        sp_album,
        sp_duration_ms,
    )
}

fn pick_best_from_candidates(
    country: &str,
    candidates: Vec<CandidateMeta>,
    sp_title: &str,
    sp_artist: &str,
    sp_album: Option<&str>,
    sp_duration_ms: u64,
) -> Option<CatalogMatch> {
    let mut best: Option<CatalogMatch> = None;

    for item in candidates {
        let candidate = build_scored_catalog_match(
            country,
            item.track_id,
            item.collection_id,
            item.track_name,
            item.artist_name,
            item.album_name.as_deref(),
            item.web_url,
            item.duration_ms,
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
    fn extracts_bundle_path_and_jwt_token() {
        let html = r#"<script type="module" crossorigin src="/assets/index~B8RKPfmaCI.js"></script>"#;
        assert_eq!(
            extract_bundle_path_from_html(html),
            Some("/assets/index~B8RKPfmaCI.js")
        );
        let js = r#"const token="eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBTestPayload1234567890.SigPartAbCdEfGhIjKlMnOpQrStUvWxYz";"#;
        assert!(extract_jwt_from_js(js).is_some_and(|t| t.starts_with("eyJhbGci")));
    }

    #[test]
    fn parses_amp_api_and_ssr_candidates() {
        let amp_json: Value = serde_json::json!({
            "results": {
                "songs": {
                    "data": [{
                        "id": "697195462",
                        "attributes": {
                            "name": "One More Time",
                            "artistName": "Daft Punk",
                            "albumName": "Discovery",
                            "durationInMillis": 320357,
                            "url": "https://music.apple.com/us/album/one-more-time/697194953?i=697195462"
                        }
                    }]
                }
            }
        });
        let amp_cands = parse_amp_api_candidates(&amp_json);
        assert_eq!(amp_cands.len(), 1);
        assert_eq!(amp_cands[0].collection_id, 697194953);
        let best = pick_best_from_candidates(
            "US",
            amp_cands,
            "One More Time",
            "Daft Punk",
            Some("Discovery"),
            320_000,
        )
        .expect("should match AMP candidate");
        assert!(best.score > 0.95);
        assert_eq!(
            best.music_url,
            "music://music.apple.com/us/album/one-more-time/697194953?i=697195462"
        );

        let ssr_html = r#"<script type="application/json" id="serialized-server-data">[{"items":[{"id":"track-section - song - 697195462","title":"One More Time","subtitleLinks":[{"title":"Daft Punk"}],"contentDescriptor":{"kind":"song","identifiers":{"storeAdamID":"697195462"},"url":"https://music.apple.com/us/album/one-more-time/697194953?i=697195462"}}]}]</script>"#;
        let ssr_cands = parse_serialized_server_data_candidates(ssr_html);
        assert_eq!(ssr_cands.len(), 1);
        assert_eq!(ssr_cands[0].artist_name, "Daft Punk");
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
