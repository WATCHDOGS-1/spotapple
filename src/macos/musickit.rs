use serde::Deserialize;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;

pub const KEYCHAIN_ACCOUNT_DEVELOPER_TOKEN: &str = "apple_music_developer_token";
pub const KEYCHAIN_ACCOUNT_USER_TOKEN: &str = "apple_music_user_token";

extern "C" {
    fn spotapple_swift_free_cstr(ptr: *mut c_char);
    fn spotapple_swift_probe_capabilities() -> *mut c_char;
    fn spotapple_keychain_set_secret(account: *const c_char, secret: *const c_char) -> i32;
    fn spotapple_keychain_delete_secret(account: *const c_char) -> i32;
    fn spotapple_swift_musickit_search(term: *const c_char, limit: i32) -> *mut c_char;
    fn spotapple_swift_api_catalog_search(
        storefront: *const c_char,
        term: *const c_char,
        limit: i32,
    ) -> *mut c_char;
    fn spotapple_swift_api_stage_track(
        catalog_id: *const c_char,
        cached_playlist_id: *const c_char,
    ) -> *mut c_char;
}

fn take_swift_cstr(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { spotapple_swift_free_cstr(ptr) };
    s
}

#[derive(Debug, Clone, Deserialize)]
pub struct MusicKitCapabilities {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub has_musickit_entitlement: bool,
    #[serde(default)]
    pub music_authorization_status: String,
    #[serde(default)]
    pub music_library_read_available: bool,
    #[serde(default)]
    pub music_library_write_available: bool,
    #[serde(default)]
    pub system_music_player_available: bool,
    #[serde(default)]
    pub has_developer_token: bool,
    #[serde(default)]
    pub has_user_token: bool,
}

impl MusicKitCapabilities {
    pub fn can_use_api_catalog(&self) -> bool {
        self.has_developer_token
    }

    pub fn can_use_api_staging(&self) -> bool {
        self.has_developer_token && self.has_user_token
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SwiftCatalogCandidate {
    pub id: String,
    pub title: String,
    pub artist_name: String,
    #[serde(default)]
    pub album_title: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwiftApiError {
    EntitlementMissing,
    AuthUnavailable,
    AuthDenied,
    AuthExpired,
    RateLimited,
    PlaylistNotFound,
    NetworkError(String),
    Other(String),
}

#[derive(Debug, Deserialize)]
struct SwiftSearchPayload {
    status: String,
    #[serde(default)]
    items: Vec<SwiftCatalogCandidate>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    http_status: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct SwiftStagePayload {
    status: String,
    #[serde(default)]
    playlist_id: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    http_status: Option<u16>,
}

pub fn probe_capabilities() -> Result<MusicKitCapabilities, String> {
    let raw = take_swift_cstr(unsafe { spotapple_swift_probe_capabilities() });
    let caps = serde_json::from_str::<MusicKitCapabilities>(&raw)
        .map_err(|e| format!("Failed to parse Swift capability payload: {e}"))?;
    if caps.status != "ok" {
        return Err(format!("Swift capability probe returned status '{}'", caps.status));
    }
    Ok(caps)
}

pub fn set_keychain_token(account: &str, secret: &str) -> Result<(), String> {
    let acc_c = CString::new(account).map_err(|e| e.to_string())?;
    let sec_c = CString::new(secret.trim()).map_err(|e| e.to_string())?;
    let code = unsafe { spotapple_keychain_set_secret(acc_c.as_ptr(), sec_c.as_ptr()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("Keychain write failed (status {code})"))
    }
}

pub fn delete_keychain_token(account: &str) -> Result<(), String> {
    let acc_c = CString::new(account).map_err(|e| e.to_string())?;
    let code = unsafe { spotapple_keychain_delete_secret(acc_c.as_ptr()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("Keychain delete failed (status {code})"))
    }
}

fn parse_search_payload(raw: &str) -> Result<Vec<SwiftCatalogCandidate>, SwiftApiError> {
    let payload: SwiftSearchPayload = serde_json::from_str(raw)
        .map_err(|e| SwiftApiError::Other(format!("decode error: {e}")))?;
    match payload.status.as_str() {
        "ok" => Ok(payload.items),
        "entitlement_missing" => Err(SwiftApiError::EntitlementMissing),
        "auth_unavailable" => Err(SwiftApiError::AuthUnavailable),
        "auth_denied" => Err(SwiftApiError::AuthDenied),
        "auth_expired" => Err(SwiftApiError::AuthExpired),
        "rate_limited" => Err(SwiftApiError::RateLimited),
        "network_error" => Err(SwiftApiError::NetworkError(
            payload
                .http_status
                .map(|c| format!("HTTP {c}"))
                .or(payload.error)
                .unwrap_or_else(|| "network_error".to_string()),
        )),
        other => Err(SwiftApiError::Other(
            payload.error.unwrap_or_else(|| other.to_string()),
        )),
    }
}

pub async fn musickit_catalog_search(
    term: &str,
    limit: usize,
) -> Result<Vec<SwiftCatalogCandidate>, SwiftApiError> {
    let term_owned = term.to_string();
    let lim = limit.clamp(1, 25) as i32;
    let raw = tokio::task::spawn_blocking(move || {
        let Ok(term_c) = CString::new(term_owned) else {
            return String::new();
        };
        take_swift_cstr(unsafe { spotapple_swift_musickit_search(term_c.as_ptr(), lim) })
    })
    .await
    .map_err(|e| SwiftApiError::Other(e.to_string()))?;
    parse_search_payload(&raw)
}

pub async fn api_catalog_search(
    storefront: &str,
    term: &str,
    limit: usize,
) -> Result<Vec<SwiftCatalogCandidate>, SwiftApiError> {
    let sf = storefront.to_ascii_lowercase();
    let t = term.to_string();
    let lim = limit.clamp(1, 25) as i32;
    let raw = tokio::task::spawn_blocking(move || {
        let (Ok(sf_c), Ok(t_c)) = (CString::new(sf), CString::new(t)) else {
            return String::new();
        };
        take_swift_cstr(unsafe {
            spotapple_swift_api_catalog_search(sf_c.as_ptr(), t_c.as_ptr(), lim)
        })
    })
    .await
    .map_err(|e| SwiftApiError::Other(e.to_string()))?;
    parse_search_payload(&raw)
}

pub async fn api_stage_track_to_playlist(
    catalog_track_id: u64,
    cached_playlist_id: Option<&str>,
) -> Result<String, SwiftApiError> {
    let cat_str = catalog_track_id.to_string();
    let pl_opt = cached_playlist_id.map(|s| s.to_string());
    let raw = tokio::task::spawn_blocking(move || {
        let Ok(cat_c) = CString::new(cat_str) else {
            return String::new();
        };
        let pl_c = pl_opt.and_then(|s| CString::new(s).ok());
        let pl_ptr = pl_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
        take_swift_cstr(unsafe { spotapple_swift_api_stage_track(cat_c.as_ptr(), pl_ptr) })
    })
    .await
    .map_err(|e| SwiftApiError::Other(e.to_string()))?;

    let payload: SwiftStagePayload = serde_json::from_str(&raw)
        .map_err(|e| SwiftApiError::Other(format!("decode error: {e}")))?;
    match payload.status.as_str() {
        "ok" => Ok(payload.playlist_id.unwrap_or_default()),
        "auth_unavailable" => Err(SwiftApiError::AuthUnavailable),
        "auth_expired" => Err(SwiftApiError::AuthExpired),
        "rate_limited" => Err(SwiftApiError::RateLimited),
        "playlist_not_found" => Err(SwiftApiError::PlaylistNotFound),
        "network_error" => Err(SwiftApiError::NetworkError(
            payload
                .http_status
                .map(|c| format!("HTTP {c}"))
                .or(payload.error)
                .unwrap_or_else(|| "network_error".to_string()),
        )),
        other => Err(SwiftApiError::Other(
            payload.error.unwrap_or_else(|| other.to_string()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_swift_musickit_capabilities_safely() {
        let caps = probe_capabilities().expect("capability probe should succeed");
        assert_eq!(caps.status, "ok");
        assert!(!caps.music_library_write_available);
        assert!(!caps.system_music_player_available);
    }

    #[test]
    fn parses_search_error_states_cleanly() {
        assert_eq!(
            parse_search_payload(r#"{"status":"entitlement_missing"}"#),
            Err(SwiftApiError::EntitlementMissing)
        );
        assert_eq!(
            parse_search_payload(r#"{"status":"auth_expired","http_status":401}"#),
            Err(SwiftApiError::AuthExpired)
        );
        assert_eq!(
            parse_search_payload(r#"{"status":"auth_unavailable"}"#),
            Err(SwiftApiError::AuthUnavailable)
        );
    }
}
