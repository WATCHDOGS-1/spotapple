use crate::normalize::{normalize_title, score_candidate};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use tokio::process::Command;

pub const TEMP_PLAYLIST_NAME: &str = "zzzSpotAppleCache";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerState {
    Playing,
    Paused,
    Stopped,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct MusicStatus {
    pub state: PlayerState,
    pub track_name: String,
    pub position_secs: f64,
}

extern "C" {
    fn spotapple_osa_run_source(source_utf8: *const c_char, err_out: *mut *mut c_char) -> *mut c_char;
    fn spotapple_osa_cached(kind: i32, err_out: *mut *mut c_char) -> *mut c_char;
    fn spotapple_is_music_frontmost() -> bool;
    fn spotapple_is_music_hidden() -> bool;
    fn spotapple_frontmost_pid() -> i32;
    fn spotapple_frontmost_bundle_id() -> *mut c_char;
    fn spotapple_ensure_music_unhidden();
    fn spotapple_free_cstr(p: *mut c_char);
}

pub fn is_music_frontmost() -> bool {
    unsafe { spotapple_is_music_frontmost() }
}

pub fn is_music_hidden() -> bool {
    unsafe { spotapple_is_music_hidden() }
}

pub fn frontmost_pid() -> i32 {
    unsafe { spotapple_frontmost_pid() }
}

pub fn frontmost_bundle_id() -> String {
    take_cstr(unsafe { spotapple_frontmost_bundle_id() }).unwrap_or_default()
}

fn take_cstr(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { spotapple_free_cstr(ptr) };
    Some(s)
}

fn escape_applescript_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn is_valid_persistent_id(pid: &str) -> bool {
    !pid.is_empty()
        && pid.len() <= 64
        && pid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn is_valid_apple_music_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    url.starts_with("music://music.apple.com/")
        || url.starts_with("music://itunes.apple.com/")
        || url.starts_with("https://music.apple.com/")
        || url.starts_with("https://itunes.apple.com/")
}

async fn run_osa_source(script: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let c = CString::new(script).map_err(|e| e.to_string())?;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let res_ptr = unsafe { spotapple_osa_run_source(c.as_ptr(), &mut err_ptr) };
        if let Some(err) = take_cstr(err_ptr) {
            if !res_ptr.is_null() {
                unsafe { spotapple_free_cstr(res_ptr) };
            }
            return Err(err);
        }
        Ok(take_cstr(res_ptr).unwrap_or_default().trim().to_string())
    })
    .await
    .map_err(|e| format!("AppleScript worker join error: {e}"))?
}

async fn run_osa_cached(kind: i32) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let res_ptr = unsafe { spotapple_osa_cached(kind, &mut err_ptr) };
        if let Some(err) = take_cstr(err_ptr) {
            if !res_ptr.is_null() {
                unsafe { spotapple_free_cstr(res_ptr) };
            }
            return Err(err);
        }
        Ok(take_cstr(res_ptr).unwrap_or_default().trim().to_string())
    })
    .await
    .map_err(|e| format!("AppleScript worker join error: {e}"))?
}

pub async fn ensure_music_launched_background() {
    let _ = Command::new("open")
        .args(["-g", "-a", "Music"])
        .output()
        .await;
}

pub async fn open_music_app() {
    let _ = Command::new("open").args(["-a", "Music"]).output().await;
}

pub fn ensure_music_window_visible_background() {
    unsafe { spotapple_ensure_music_unhidden() };
}

pub async fn ensure_and_clear_temp_playlist(stale_pids: &[String]) -> Result<(), String> {
    let pname = escape_applescript_str(TEMP_PLAYLIST_NAME);
    let mut del_lib = String::new();
    for pid in stale_pids {
        if !is_valid_persistent_id(pid) {
            continue;
        }
        let esc = escape_applescript_str(pid);
        del_lib.push_str(&format!(
            "    try\n\
             \x20       set lt to first track of library playlist 1 whose persistent ID is \"{esc}\"\n\
             \x20       if not (favorited of lt) then delete lt\n\
             \x20   end try\n"
        ));
    }

    let script = format!(
        r#"tell application "Music"
    if not (exists user playlist "{pname}") then
        make new user playlist with properties {{name:"{pname}"}}
    else
        try
            delete every track of user playlist "{pname}"
        end try
    end if
{del_lib}end tell"#
    );
    run_osa_source(script).await.map(|_| ())
}

pub async fn clear_temp_playlist(session_pids: &[String]) -> Result<(), String> {
    ensure_and_clear_temp_playlist(session_pids).await
}

pub async fn ensure_and_load_temp_playlist_tracks() -> Result<Vec<(String, String)>, String> {
    let pname = escape_applescript_str(TEMP_PLAYLIST_NAME);
    let script = format!(
        r#"tell application "Music"
    if not (exists user playlist "{pname}") then
        make new user playlist with properties {{name:"{pname}"}}
        return ""
    end if
    set pl to user playlist "{pname}"
    set n to count of tracks of pl
    if n = 0 then return ""
    set outRows to {{}}
    repeat with i from 1 to n
        set t to track i of pl
        set end of outRows to ((persistent ID of t as text) & tab & (name of t as text))
    end repeat
    set AppleScript's text item delimiters to linefeed
    return outRows as text
end tell"#
    );
    let raw = run_osa_source(script).await?;
    let mut rows = Vec::new();
    for line in raw.lines() {
        if let Some((pid, name)) = line.split_once('\t') {
            let pid = pid.trim().to_string();
            let name = name.trim().to_string();
            if is_valid_persistent_id(&pid) && !name.is_empty() {
                rows.push((pid, name));
            }
        }
    }
    Ok(rows)
}

pub async fn play_library_track(persistent_id: &str) -> Result<(), String> {
    if !is_valid_persistent_id(persistent_id) {
        return Err("Invalid Apple Music persistent ID".to_string());
    }
    let id_esc = escape_applescript_str(persistent_id);
    let script = format!(
        r#"with timeout of 3 seconds
    tell application "Music"
        set t to first track of library playlist 1 whose persistent ID is "{id_esc}"
        play t
    end tell
end timeout"#
    );
    run_osa_source(script).await.map(|_| ())
}

pub async fn play_temp_playlist_track(persistent_id: &str) -> Result<(), String> {
    if !is_valid_persistent_id(persistent_id) {
        return Err("Invalid temporary playlist persistent ID".to_string());
    }
    let pname = escape_applescript_str(TEMP_PLAYLIST_NAME);
    let id_esc = escape_applescript_str(persistent_id);
    let script = format!(
        r#"with timeout of 3 seconds
    tell application "Music"
        set t to first track of user playlist "{pname}" whose persistent ID is "{id_esc}"
        play t
    end tell
end timeout"#
    );
    run_osa_source(script).await.map(|_| ())
}

pub async fn verify_temp_playlist_track(persistent_id: &str) -> Result<bool, String> {
    if !is_valid_persistent_id(persistent_id) {
        return Ok(false);
    }
    let pname = escape_applescript_str(TEMP_PLAYLIST_NAME);
    let id_esc = escape_applescript_str(persistent_id);
    let script = format!(
        r#"with timeout of 2 seconds
    tell application "Music"
        if not (exists user playlist "{pname}") then return "0"
        if exists (some track of user playlist "{pname}" whose persistent ID is "{id_esc}") then
            return "1"
        end if
        return "0"
    end tell
end timeout"#
    );
    Ok(run_osa_source(script).await? == "1")
}

pub async fn music_browser_window_count() -> Result<usize, String> {
    let raw = run_osa_source(
        r#"with timeout of 2 seconds
    tell application "Music" to return (count of browser windows) as text
end timeout"#
            .to_string(),
    )
    .await?;
    Ok(raw.trim().parse::<usize>().unwrap_or(0))
}

#[derive(Debug, Clone)]
pub struct TempPlaylistTrack {
    pub persistent_id: String,
    pub name: String,
    pub artist: String,
    pub duration_ms: u64,
}

/// Fetches all tracks currently in `zzzSpotAppleCache` with metadata in a single AppleScript call.
pub async fn load_temp_playlist_tracks_detailed() -> Result<Vec<TempPlaylistTrack>, String> {
    let pname = escape_applescript_str(TEMP_PLAYLIST_NAME);
    let script = format!(
        r#"with timeout of 2 seconds
    tell application "Music"
        if not (exists user playlist "{pname}") then return ""
        set pl to user playlist "{pname}"
        set n to count of tracks of pl
        if n = 0 then return ""
        set outRows to {{}}
        repeat with i from n to 1 by -1
            set t to track i of pl
            set tArtist to ""
            try
                set tArtist to (artist of t as text)
            end try
            set tDur to 0
            try
                set tDur to duration of t
            end try
            set end of outRows to ((persistent ID of t as text) & tab & (name of t as text) & tab & tArtist & tab & (tDur as text))
        end repeat
        set AppleScript's text item delimiters to linefeed
        return outRows as text
    end tell
end timeout"#
    );
    let raw = run_osa_source(script).await?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for line in raw.lines() {
        let mut parts = line.splitn(4, '\t');
        let pid = parts.next().unwrap_or("").trim().to_string();
        let name = parts.next().unwrap_or("").trim().to_string();
        let artist = parts.next().unwrap_or("").trim().to_string();
        let dur_secs = parts
            .next()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.0);
        let duration_ms = if dur_secs.is_finite() && dur_secs > 0.0 {
            (dur_secs * 1000.0).round() as u64
        } else {
            0
        };
        if is_valid_persistent_id(&pid) && !name.is_empty() {
            rows.push(TempPlaylistTrack {
                persistent_id: pid,
                name,
                artist,
                duration_ms,
            });
        }
    }
    Ok(rows)
}

/// Scans all tracks in `zzzSpotAppleCache` and returns a matching `(persistent_id, name)` if present.
pub async fn find_temp_playlist_match(
    expected_title: &str,
    expected_artist: &str,
    expected_duration_ms: u64,
) -> Result<Option<(String, String)>, String> {
    let rows = load_temp_playlist_tracks_detailed().await?;
    if rows.is_empty() {
        return Ok(None);
    }

    let expected_norm = normalize_title(expected_title);
    let mut best: Option<(String, String, f64)> = None;

    for row in rows {
        let score = score_candidate(
            expected_title,
            expected_artist,
            None,
            expected_duration_ms,
            &row.name,
            &row.artist,
            None,
            row.duration_ms,
        );
        if score >= 0.78 && best.as_ref().map_or(true, |b| score > b.2) {
            best = Some((row.persistent_id.clone(), row.name.clone(), score));
            continue;
        }
        if best.is_none() && expected_artist.trim().is_empty() {
            let norm_name = normalize_title(&row.name);
            if !expected_norm.is_empty()
                && !norm_name.is_empty()
                && (norm_name == expected_norm
                    || norm_name.contains(&expected_norm)
                    || expected_norm.contains(&norm_name))
            {
                best = Some((row.persistent_id, row.name, 0.78));
            }
        }
    }

    Ok(best.map(|(pid, name, _)| (pid, name)))
}

pub async fn find_temp_playlist_recent(expected_title: &str) -> Result<Option<(String, String)>, String> {
    find_temp_playlist_match(expected_title, "", 0).await
}

pub async fn find_and_play_temp_playlist_recent(expected_title: &str) -> Result<Option<(String, String)>, String> {
    if let Some((pid, name)) = find_temp_playlist_recent(expected_title).await? {
        play_temp_playlist_track(&pid).await?;
        return Ok(Some((pid, name)));
    }
    Ok(None)
}

pub async fn open_catalog_url(music_url: &str) -> Result<(), String> {
    if !is_valid_apple_music_url(music_url) {
        return Err(format!("Rejected non-Apple Music URL: {music_url}"));
    }
    ensure_music_window_visible_background();
    let url_esc = escape_applescript_str(music_url);
    let script = format!(
        r#"tell application "Music"
    if (count of browser windows) is 0 then reopen
    open location "{url_esc}"
end tell"#
    );
    run_osa_source(script).await.map(|_| ())
}

/// Strictly non-activating, non-unhiding URL navigation for background staging only.
/// Refuses to proceed if Music.app is frontmost, hidden (open location unhides it),
/// or has 0 browser windows (avoids calling `reopen`).
pub async fn open_catalog_url_background_safe(music_url: &str) -> Result<(), String> {
    if !is_valid_apple_music_url(music_url) {
        return Err(format!("Rejected non-Apple Music URL: {music_url}"));
    }
    if is_music_frontmost() {
        return Err("Music.app is frontmost; skipping background navigation".to_string());
    }
    if is_music_hidden() {
        return Err("Music.app is hidden; skipping background navigation to preserve hidden state".to_string());
    }
    if music_browser_window_count().await? == 0 {
        return Err("Music.app has no browser windows; skipping reopen to avoid focus change".to_string());
    }
    let url_esc = escape_applescript_str(music_url);
    let script = format!(
        r#"tell application "Music"
    open location "{url_esc}"
end tell"#
    );
    run_osa_source(script).await.map(|_| ())
}

pub async fn advance_next_and_play() -> Result<(), String> {
    run_osa_cached(3).await.map(|_| ())
}

pub async fn pause() -> Result<(), String> {
    run_osa_cached(1).await.map(|_| ())
}

pub async fn resume_and_seek(position_secs: Option<f64>) -> Result<(), String> {
    match position_secs {
        Some(pos) => {
            let script = format!(
                r#"tell application "Music"
    if player state is not playing then play
    set player position to {:.2}
end tell"#,
                pos.max(0.0)
            );
            run_osa_source(script).await.map(|_| ())
        }
        None => run_osa_cached(2).await.map(|_| ()),
    }
}

pub async fn set_position(position_secs: f64) -> Result<(), String> {
    let script = format!(
        r#"tell application "Music" to set player position to {:.2}"#,
        position_secs.max(0.0)
    );
    run_osa_source(script).await.map(|_| ())
}

pub async fn get_status() -> Result<MusicStatus, String> {
    let raw = run_osa_cached(4).await?;
    let mut parts = raw.splitn(3, '\t');
    let st_raw = parts.next().unwrap_or("stopped");
    let track_name = parts.next().unwrap_or("").to_string();
    let position_secs = parts
        .next()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    let state = match st_raw.trim() {
        "playing" => PlayerState::Playing,
        "paused" => PlayerState::Paused,
        "stopped" => PlayerState::Stopped,
        other => PlayerState::Other(other.to_string()),
    };
    Ok(MusicStatus {
        state,
        track_name,
        position_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_apple_music_urls_strictly() {
        assert!(is_valid_apple_music_url(
            "music://music.apple.com/in/album/sports-car/1779319620?i=1779319634"
        ));
        assert!(is_valid_apple_music_url("https://music.apple.com/us/song/123"));
        assert!(!is_valid_apple_music_url("file:///etc/passwd"));
        assert!(!is_valid_apple_music_url("javascript:alert(1)"));
        assert!(!is_valid_apple_music_url(
            "music://music.apple.com/in/album/test\n\" & do shell script \"id"
        ));
    }

    #[test]
    fn sanitizes_applescript_and_persistent_ids() {
        assert_eq!(escape_applescript_str("a\"b\\c\n\td"), "a\\\"b\\\\c  d");
        assert!(is_valid_persistent_id("D37DDFBB19BD16F6"));
        assert!(!is_valid_persistent_id("ABC\" & do shell script \"id"));
    }
}
