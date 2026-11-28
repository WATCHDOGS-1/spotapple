use crate::normalize::normalize_title;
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

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideBySideLayout {
    pub spotify_x: i32,
    pub spotify_y: i32,
    pub spotify_w: i32,
    pub spotify_h: i32,
    pub mini_x: i32,
    pub mini_y: i32,
    pub mini_w: i32,
    pub mini_h: i32,
}

extern "C" {
    fn spotapple_osa_run_source(source_utf8: *const c_char, err_out: *mut *mut c_char) -> *mut c_char;
    fn spotapple_osa_cached(kind: i32, err_out: *mut *mut c_char) -> *mut c_char;
    fn spotapple_is_music_frontmost() -> bool;
    fn spotapple_ensure_music_unhidden();
    fn spotapple_focus_guard_begin() -> *mut std::ffi::c_void;
    fn spotapple_focus_guard_end(raw_token: *mut std::ffi::c_void);
    fn spotapple_open_url_background(
        url_utf8: *const c_char,
        restore_focus: bool,
        err_out: *mut *mut c_char,
    ) -> bool;
    fn spotapple_post_return_to_pid(pid: i32) -> bool;
    fn spotapple_compute_side_by_side_layout(out: *mut SideBySideLayout);
    fn spotapple_arrange_music_windows(
        layout: *const SideBySideLayout,
        open_mini_player: bool,
        bring_to_front: bool,
    ) -> bool;
    fn spotapple_free_cstr(p: *mut c_char);
}

pub struct FocusGuard {
    token: *mut std::ffi::c_void,
}

impl FocusGuard {
    pub fn enter() -> Self {
        let token = unsafe { spotapple_focus_guard_begin() };
        Self { token }
    }
}

impl Drop for FocusGuard {
    fn drop(&mut self) {
        if !self.token.is_null() {
            unsafe { spotapple_focus_guard_end(self.token) };
            self.token = std::ptr::null_mut();
        }
    }
}

pub fn post_return_to_pid(pid: i32) -> bool {
    unsafe { spotapple_post_return_to_pid(pid) }
}

pub fn is_music_frontmost() -> bool {
    unsafe { spotapple_is_music_frontmost() }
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

pub fn compute_side_by_side_layout() -> SideBySideLayout {
    let mut layout = SideBySideLayout {
        spotify_x: 0,
        spotify_y: 32,
        spotify_w: 1020,
        spotify_h: 840,
        mini_x: 1030,
        mini_y: 32,
        mini_w: 400,
        mini_h: 400,
    };
    unsafe { spotapple_compute_side_by_side_layout(&mut layout) };
    layout
}

pub async fn arrange_music_windows(
    layout: SideBySideLayout,
    open_mini_player: bool,
    bring_to_front: bool,
) -> bool {
    tokio::task::spawn_blocking(move || unsafe {
        spotapple_arrange_music_windows(&layout, open_mini_player, bring_to_front)
    })
    .await
    .unwrap_or(false)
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
        r#"tell application "Music"
    set t to first track of library playlist 1 whose persistent ID is "{id_esc}"
    play t
end tell"#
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
        r#"tell application "Music"
    set t to first track of user playlist "{pname}" whose persistent ID is "{id_esc}"
    play t
end tell"#
    );
    run_osa_source(script).await.map(|_| ())
}

pub async fn find_temp_playlist_recent(expected_title: &str) -> Result<Option<(String, String)>, String> {
    let pname = escape_applescript_str(TEMP_PLAYLIST_NAME);
    let script = format!(
        r#"tell application "Music"
    if not (exists user playlist "{pname}") then return ""
    set pl to user playlist "{pname}"
    set n to count of tracks of pl
    if n = 0 then return ""
    set startIdx to n - 3
    if startIdx < 1 then set startIdx to 1
    set outRows to {{}}
    repeat with i from n to startIdx by -1
        set t to track i of pl
        set end of outRows to ((persistent ID of t as text) & tab & (name of t as text))
    end repeat
    set AppleScript's text item delimiters to linefeed
    return outRows as text
end tell"#
    );
    let raw = run_osa_source(script).await?;
    if raw.is_empty() {
        return Ok(None);
    }

    let expected_norm = normalize_title(expected_title);
    for line in raw.lines() {
        let Some((pid, name)) = line.split_once('\t') else {
            continue;
        };
        let norm_name = normalize_title(name);
        if !expected_norm.is_empty()
            && !norm_name.is_empty()
            && (norm_name == expected_norm
                || norm_name.contains(&expected_norm)
                || expected_norm.contains(&norm_name))
        {
            return Ok(Some((pid.trim().to_string(), name.trim().to_string())));
        }
    }
    Ok(None)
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

    let url_owned = music_url.to_string();
    let ws_res = tokio::task::spawn_blocking(move || {
        let c = CString::new(url_owned).map_err(|e| e.to_string())?;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let ok = unsafe { spotapple_open_url_background(c.as_ptr(), true, &mut err_ptr) };
        let err_msg = take_cstr(err_ptr);
        if ok {
            Ok(())
        } else {
            Err(err_msg.unwrap_or_else(|| "NSWorkspace background open failed".to_string()))
        }
    })
    .await
    .map_err(|e| format!("NSWorkspace worker join error: {e}"))?;

    if ws_res.is_ok() {
        return Ok(());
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

    #[test]
    fn side_by_side_layout_is_non_overlapping_and_resizable() {
        let layout = compute_side_by_side_layout();
        assert!(layout.spotify_w >= 540);
        assert!(layout.spotify_h >= 300);
        assert!(layout.mini_w >= 280);
        assert!(layout.mini_h >= 220);
        assert!(layout.mini_x > layout.spotify_x + layout.spotify_w);
    }
}
