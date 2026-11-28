use crate::macos::applescript::{self, TEMP_PLAYLIST_NAME};
use crate::normalize::normalize_title;
use std::collections::VecDeque;
use std::ffi::{c_void, CStr, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

extern "C" {
    fn spotapple_music_pid() -> i32;
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type AXUIElementRef = *const c_void;
type AXError = i32;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFStringGetLength(the_string: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const i8,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut i8,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> CFTypeRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementCopyActionNames(element: AXUIElementRef, names: *mut CFArrayRef) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementSetMessagingTimeout(
        element: AXUIElementRef,
        timeout_in_seconds: f32,
    ) -> AXError;
}

struct CfRef(CFTypeRef);

impl CfRef {
    unsafe fn from_owned(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    unsafe fn from_borrowed(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            CFRetain(ptr);
            Some(Self(ptr))
        }
    }

    fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_str(s: &str) -> Option<CfRef> {
    let c = CString::new(s).ok()?;
    unsafe {
        CfRef::from_owned(CFStringCreateWithCString(
            std::ptr::null(),
            c.as_ptr(),
            K_CF_STRING_ENCODING_UTF8,
        ))
    }
}

fn cf_to_string(val: CFTypeRef) -> Option<String> {
    if val.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(val) != CFStringGetTypeID() {
            return None;
        }
        let mut buf = [0i8; 2048];
        if CFStringGetCString(
            val,
            buf.as_mut_ptr(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            return Some(
                CStr::from_ptr(buf.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            );
        }

        let len = CFStringGetLength(val);
        let max_bytes = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8);
        if max_bytes <= 0 || max_bytes > 1_048_576 {
            return None;
        }
        let mut dyn_buf = vec![0i8; (max_bytes + 1) as usize];
        if CFStringGetCString(
            val,
            dyn_buf.as_mut_ptr(),
            dyn_buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            Some(
                CStr::from_ptr(dyn_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            )
        } else {
            None
        }
    }
}

fn ax_attr(el: AXUIElementRef, attr_name: &str) -> Option<CfRef> {
    let key = cf_str(attr_name)?;
    let mut out: CFTypeRef = std::ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, key.as_ptr(), &mut out) };
    if err == 0 {
        unsafe { CfRef::from_owned(out) }
    } else {
        None
    }
}

fn ax_attr_string(el: AXUIElementRef, attr_name: &str) -> Option<String> {
    let val = ax_attr(el, attr_name)?;
    cf_to_string(val.as_ptr())
}

fn ax_attr_array(el: AXUIElementRef, attr_name: &str) -> Vec<CfRef> {
    let Some(arr) = ax_attr(el, attr_name) else {
        return Vec::new();
    };
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return Vec::new();
        }
        let n = CFArrayGetCount(arr.as_ptr());
        let mut out = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            if let Some(item) = CfRef::from_borrowed(CFArrayGetValueAtIndex(arr.as_ptr(), i)) {
                out.push(item);
            }
        }
        out
    }
}

fn ax_role(el: AXUIElementRef) -> Option<String> {
    ax_attr_string(el, "AXRole")
}

fn ax_identifier(el: AXUIElementRef) -> Option<String> {
    ax_attr_string(el, "AXIdentifier")
}

fn ax_title(el: AXUIElementRef) -> Option<String> {
    ax_attr_string(el, "AXTitle")
}

fn ax_desc(el: AXUIElementRef) -> Option<String> {
    ax_attr_string(el, "AXDescription")
}

fn ax_children(el: AXUIElementRef) -> Vec<CfRef> {
    ax_attr_array(el, "AXChildren")
}

fn ax_actions(el: AXUIElementRef) -> Vec<String> {
    let mut raw: CFArrayRef = std::ptr::null();
    let err = unsafe { AXUIElementCopyActionNames(el, &mut raw) };
    if err != 0 || raw.is_null() {
        return Vec::new();
    }
    let Some(arr) = (unsafe { CfRef::from_owned(raw) }) else {
        return Vec::new();
    };
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return Vec::new();
        }
        let n = CFArrayGetCount(arr.as_ptr());
        let mut out = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            if let Some(s) = cf_to_string(CFArrayGetValueAtIndex(arr.as_ptr(), i)) {
                out.push(s);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowButtonKind {
    Play,
    More,
    Favorite,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuItemKind {
    AddToTempPlaylist,
    AddToPlaylistSubmenu,
    PlayNow,
    PlayNext,
    Other,
}

#[derive(Debug, Default)]
struct RowTextInfo {
    title_candidates: Vec<String>,
    artist_candidates: Vec<String>,
    durations_ms: Vec<u64>,
    has_interactive_controls: bool,
}

fn is_ignored_subtree(role: &str, desc: Option<&str>, id: Option<&str>) -> bool {
    if matches!(role, "AXToolbar" | "AXMenuBar" | "AXMenu") {
        return true;
    }
    if id == Some("MiniPlayer") || desc == Some("Mini Player") {
        return true;
    }
    if id == Some("Sidebar") || desc == Some("Sidebar") {
        return true;
    }
    if role == "AXOutline" && id != Some("trackTable") && desc != Some("track list") {
        return true;
    }
    false
}

fn is_track_container(role: &str, id: Option<&str>, desc: Option<&str>) -> bool {
    if id == Some("trackTable") {
        return true;
    }
    if role == "AXTable" {
        return true;
    }
    if role == "AXList" && !is_ignored_subtree(role, desc, id) {
        return true;
    }
    false
}

fn classify_header_play_button(id: Option<&str>, title: Option<&str>, desc: Option<&str>) -> bool {
    if matches!(id, Some("play" | "playBtn")) {
        return true;
    }
    let t = title.unwrap_or("").trim();
    let d = desc.unwrap_or("").trim();
    t.eq_ignore_ascii_case("play") && (d.is_empty() || d.eq_ignore_ascii_case("play"))
}

fn classify_row_button(id: Option<&str>, title: Option<&str>, desc: Option<&str>) -> RowButtonKind {
    if matches!(id, Some("actionButton" | "moreBtn" | "moreButton")) {
        return RowButtonKind::More;
    }
    if matches!(id, Some("playButton" | "play")) {
        return RowButtonKind::Play;
    }
    if matches!(id, Some("favoriteBtn" | "favouriteBtn")) {
        return RowButtonKind::Favorite;
    }

    let d_low = desc.unwrap_or("").trim().to_ascii_lowercase();
    let t_low = title.unwrap_or("").trim().to_ascii_lowercase();

    if matches!(
        d_low.as_str(),
        "more" | "more actions" | "actions" | "..." | "…"
    ) || matches!(
        t_low.as_str(),
        "more" | "more actions" | "actions" | "..." | "…"
    ) {
        return RowButtonKind::More;
    }
    if matches!(d_low.as_str(), "play" | "play song")
        || matches!(t_low.as_str(), "play" | "play song")
    {
        return RowButtonKind::Play;
    }
    if d_low.contains("favo") || t_low.contains("favo") {
        return RowButtonKind::Favorite;
    }
    RowButtonKind::Other
}

fn classify_menu_item(title: &str, id: Option<&str>, temp_playlist_name: &str) -> MenuItemKind {
    let trimmed = title.trim();
    if trimmed == temp_playlist_name {
        return MenuItemKind::AddToTempPlaylist;
    }
    let low = trimmed.to_ascii_lowercase();
    let id_low = id.unwrap_or("").to_ascii_lowercase();

    if id_low.contains("addtoplaylist")
        || matches!(low.as_str(), "add to playlist" | "add to a playlist")
    {
        return MenuItemKind::AddToPlaylistSubmenu;
    }
    if matches!(low.as_str(), "play" | "play now" | "play song")
        || matches!(id_low.as_str(), "play" | "playnow" | "playsong")
    {
        return MenuItemKind::PlayNow;
    }
    if low == "play next" || id_low == "playnext" {
        return MenuItemKind::PlayNext;
    }
    MenuItemKind::Other
}

fn parse_duration_ms_from_text(s: &str) -> Option<u64> {
    let clean = s.trim();
    if clean.is_empty() || clean.starts_with('-') {
        return None;
    }
    let mut parts = clean.split(':');
    let a = parts.next()?.parse::<u64>().ok()?;
    let b_str = parts.next()?;
    if b_str.len() != 2 {
        return None;
    }
    let b = b_str.parse::<u64>().ok()?;
    if b >= 60 {
        return None;
    }
    if let Some(c_str) = parts.next() {
        if parts.next().is_some() || c_str.len() != 2 {
            return None;
        }
        let c = c_str.parse::<u64>().ok()?;
        if c >= 60 {
            return None;
        }
        Some((a * 3600 + b * 60 + c) * 1000)
    } else {
        Some((a * 60 + b) * 1000)
    }
}

fn score_track_row(
    info: &RowTextInfo,
    norm_target: &str,
    norm_artist: &str,
    expected_duration_ms: u64,
) -> i32 {
    if !info.has_interactive_controls && info.durations_ms.is_empty() {
        return 0;
    }

    let mut has_exact_title = false;
    let mut has_partial_title = false;
    let mut has_secondary_artist = false;
    let mut has_any_artist = false;

    for t in &info.title_candidates {
        let nt = normalize_title(t);
        if nt.is_empty() {
            continue;
        }
        if nt == norm_target {
            has_exact_title = true;
        } else if nt.len() >= 3
            && norm_target.len() >= 3
            && (nt.contains(norm_target) || norm_target.contains(&nt))
        {
            has_partial_title = true;
        }
        if !norm_artist.is_empty() && (nt.contains(norm_artist) || norm_artist.contains(&nt)) {
            has_any_artist = true;
        }
    }

    for a in &info.artist_candidates {
        let na = normalize_title(a);
        if na.is_empty() {
            continue;
        }
        if !norm_artist.is_empty() && (na.contains(norm_artist) || norm_artist.contains(&na)) {
            has_secondary_artist = true;
            has_any_artist = true;
        }
    }

    let mut score = if has_exact_title {
        100
    } else if has_partial_title {
        60
    } else {
        0
    };

    if score == 0 {
        return 0;
    }

    if has_secondary_artist {
        score += 25;
    } else if has_any_artist {
        score += 15;
    }

    if expected_duration_ms > 0 && !info.durations_ms.is_empty() {
        let best_diff = info
            .durations_ms
            .iter()
            .map(|&d| d.abs_diff(expected_duration_ms))
            .min()
            .unwrap_or(u64::MAX);
        if best_diff <= 4_000 {
            score += 15;
        } else if best_diff <= 10_000 {
            score += 5;
        } else if best_diff >= 25_000 {
            score -= 20;
        }
    }

    score
}

fn find_all_by_role_bounded(
    root: AXUIElementRef,
    target_role: &str,
    out: &mut Vec<CfRef>,
    depth: usize,
    max_depth: usize,
) {
    if depth > max_depth {
        return;
    }
    let role = ax_role(root).unwrap_or_default();
    if depth > 0 && is_ignored_subtree(&role, ax_desc(root).as_deref(), ax_identifier(root).as_deref()) {
        return;
    }
    if role == target_role {
        if let Some(retained) = unsafe { CfRef::from_borrowed(root) } {
            out.push(retained);
        }
    }
    for child in ax_children(root) {
        find_all_by_role_bounded(child.as_ptr(), target_role, out, depth + 1, max_depth);
    }
}

fn find_menus_bounded(
    root: AXUIElementRef,
    out: &mut Vec<CfRef>,
    depth: usize,
    max_depth: usize,
) {
    if depth > max_depth {
        return;
    }
    let role = ax_role(root).unwrap_or_default();
    if matches!(role.as_str(), "AXMenuBar" | "AXToolbar") {
        return;
    }
    if role == "AXMenu" {
        if let Some(retained) = unsafe { CfRef::from_borrowed(root) } {
            out.push(retained);
        }
        return;
    }
    for child in ax_children(root) {
        find_menus_bounded(child.as_ptr(), out, depth + 1, max_depth);
    }
}

fn find_track_container_fast(win: AXUIElementRef) -> Option<CfRef> {
    let mut queue: VecDeque<(CfRef, usize)> = VecDeque::new();
    let root = unsafe { CfRef::from_borrowed(win)? };
    queue.push_back((root, 0));

    let mut fallback_list: Option<CfRef> = None;
    let mut fallback_scroll: Option<CfRef> = None;

    while let Some((node, depth)) = queue.pop_front() {
        let role = ax_role(node.as_ptr()).unwrap_or_default();
        let desc = ax_desc(node.as_ptr());
        let id = ax_identifier(node.as_ptr());

        if depth > 0 && is_ignored_subtree(&role, desc.as_deref(), id.as_deref()) {
            continue;
        }
        if id.as_deref() == Some("trackTable") || role == "AXTable" {
            return Some(node);
        }
        if is_track_container(&role, id.as_deref(), desc.as_deref()) && fallback_list.is_none() {
            fallback_list = unsafe { CfRef::from_borrowed(node.as_ptr()) };
        }
        // SwiftUI LazyVStack fallback: non-sidebar scroll area containing group rows
        if role == "AXScrollArea"
            && fallback_scroll.is_none()
            && ax_children(node.as_ptr())
                .iter()
                .any(|c| matches!(ax_role(c.as_ptr()).as_deref(), Some("AXGroup" | "AXRow")))
        {
            fallback_scroll = unsafe { CfRef::from_borrowed(node.as_ptr()) };
        }
        if depth < 14 {
            let prefer_front = matches!(id.as_deref(), Some("detailsScroller" | "scroller"))
                || role == "AXSplitGroup";
            let children = ax_children(node.as_ptr());
            if prefer_front {
                for child in children.into_iter().rev() {
                    queue.push_front((child, depth + 1));
                }
            } else {
                for child in children {
                    queue.push_back((child, depth + 1));
                }
            }
        }
    }
    fallback_list.or(fallback_scroll)
}

fn extract_candidate_rows(container: AXUIElementRef) -> Vec<CfRef> {
    let direct_rows = ax_attr_array(container, "AXRows");
    let source = if !direct_rows.is_empty() {
        direct_rows
    } else {
        ax_children(container)
    };

    let ax_rows: Vec<CfRef> = source
        .into_iter()
        .filter(|el| ax_role(el.as_ptr()).as_deref() == Some("AXRow"))
        .collect();
    if !ax_rows.is_empty() {
        return ax_rows;
    }

    // Fallback for future SwiftUI/List containers that use AXGroup rows instead of AXRow
    ax_children(container)
        .into_iter()
        .filter(|el| matches!(ax_role(el.as_ptr()).as_deref(), Some("AXGroup" | "AXCell")))
        .collect()
}

fn collect_row_info(row: AXUIElementRef, info: &mut RowTextInfo, depth: usize) {
    if depth > 6 {
        return;
    }
    let role = ax_role(row).unwrap_or_default();
    let id = ax_identifier(row);

    if role == "AXButton" {
        info.has_interactive_controls = true;
        if classify_row_button(
            id.as_deref(),
            ax_title(row).as_deref(),
            ax_desc(row).as_deref(),
        ) != RowButtonKind::Other
        {
            return;
        }
    }
    if id.as_deref() == Some("trackNumber") {
        return;
    }

    let is_artist_node = id.as_deref() == Some("secondaryLine");
    for attr in ["AXValue", "AXTitle", "AXDescription"] {
        if let Some(s) = ax_attr_string(row, attr) {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(ms) = parse_duration_ms_from_text(trimmed) {
                info.durations_ms.push(ms);
                continue;
            }
            if is_artist_node {
                info.artist_candidates.push(trimmed.to_string());
            } else if role != "AXButton" {
                info.title_candidates.push(trimmed.to_string());
            }
        }
    }

    for child in ax_children(row) {
        collect_row_info(child.as_ptr(), info, depth + 1);
    }
}

fn ax_perform(el: AXUIElementRef, action_name: &str) -> AXError {
    let Some(action) = cf_str(action_name) else {
        return -1;
    };
    unsafe { AXUIElementPerformAction(el, action.as_ptr()) }
}

fn ax_set_bool(el: AXUIElementRef, attr_name: &str) -> AXError {
    let Some(attr) = cf_str(attr_name) else {
        return -1;
    };
    unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), kCFBooleanTrue) }
}

fn ax_set_selected(el: AXUIElementRef) -> AXError {
    ax_set_bool(el, "AXSelected")
}

fn ax_set_string(el: AXUIElementRef, attr_name: &str, value: &str) -> AXError {
    let (Some(attr), Some(val)) = (cf_str(attr_name), cf_str(value)) else {
        return -1;
    };
    unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), val.as_ptr()) }
}

pub fn is_process_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

fn find_music_pid() -> Option<i32> {
    let pid = unsafe { spotapple_music_pid() };
    if pid > 0 {
        Some(pid)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogPlayTrigger {
    StartedDirect,
    AddedToTempPlaylist,
    QueuedPlayNext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxPlayError {
    NotTrusted,
    Cancelled,
    DeferredBusy,
    FocusStolen,
    Other(String),
}

impl std::fmt::Display for AxPlayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotTrusted => write!(f, "Accessibility permission not granted for SpotApple"),
            Self::Cancelled => write!(f, "Cancelled by newer track change"),
            Self::DeferredBusy => write!(f, "Deferred because Music.app is currently active or hidden"),
            Self::FocusStolen => write!(f, "Aborted because Music.app activated during background staging"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

fn is_mini_player_window(win: AXUIElementRef) -> bool {
    if ax_title(win)
        .as_deref()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("Mini Player"))
    {
        return true;
    }
    ax_identifier(win)
        .as_deref()
        .is_some_and(|id| id.contains("MiniPlayer"))
}

fn push_unique_window(out: &mut Vec<CfRef>, w: CfRef) {
    let ptr = w.as_ptr();
    if out
        .iter()
        .any(|existing| unsafe { CFEqual(existing.as_ptr(), ptr) != 0 })
    {
        return;
    }
    out.push(w);
}

fn collect_candidate_windows(app: AXUIElementRef) -> Vec<CfRef> {
    let mut main_windows = Vec::new();
    let mut all_windows = Vec::new();
    for w in ax_attr_array(app, "AXWindows") {
        let is_mini = is_mini_player_window(w.as_ptr());
        if !is_mini {
            if let Some(cloned) = unsafe { CfRef::from_borrowed(w.as_ptr()) } {
                push_unique_window(&mut main_windows, cloned);
            }
        }
        push_unique_window(&mut all_windows, w);
    }
    for attr in ["AXMainWindow", "AXFocusedWindow"] {
        if let Some(w) = ax_attr(app, attr) {
            if !is_mini_player_window(w.as_ptr()) {
                push_unique_window(&mut main_windows, w);
            }
        }
    }
    if !main_windows.is_empty() {
        return main_windows;
    }
    if all_windows.is_empty() {
        for ch in ax_children(app) {
            if ax_role(ch.as_ptr()).as_deref() == Some("AXWindow")
                && !is_mini_player_window(ch.as_ptr())
            {
                push_unique_window(&mut main_windows, ch);
            }
        }
        if !main_windows.is_empty() {
            return main_windows;
        }
    }
    all_windows
}

pub fn trigger_catalog_play_blocking(
    expected_title: &str,
    expected_artist: &str,
    expected_duration_ms: u64,
    music_already_active: bool,
    active_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    run_catalog_row_action(
        expected_title,
        expected_artist,
        expected_duration_ms,
        music_already_active,
        false,
        true,
        false,
        active_gen,
        my_gen,
    )
}

pub fn stage_catalog_track_blocking(
    expected_title: &str,
    expected_artist: &str,
    expected_duration_ms: u64,
    stage_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    run_catalog_row_action(
        expected_title,
        expected_artist,
        expected_duration_ms,
        false,
        true,
        true,
        false,
        stage_gen,
        my_gen,
    )
}

pub fn stage_catalog_track_background_only(
    expected_title: &str,
    expected_artist: &str,
    expected_duration_ms: u64,
    stage_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    run_catalog_row_action(
        expected_title,
        expected_artist,
        expected_duration_ms,
        false,
        true,
        false,
        true,
        stage_gen,
        my_gen,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_catalog_row_action(
    expected_title: &str,
    expected_artist: &str,
    expected_duration_ms: u64,
    music_already_active: bool,
    stage_only: bool,
    allow_unhide: bool,
    enforce_focus_guard: bool,
    cancel_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    if !is_process_trusted() {
        return Err(AxPlayError::NotTrusted);
    }

    let _focus_guard = (!applescript::is_music_frontmost()).then(applescript::FocusGuard::enter);
    if enforce_focus_guard && (applescript::is_music_frontmost() || applescript::is_music_hidden()) {
        return Err(AxPlayError::DeferredBusy);
    }
    if allow_unhide {
        applescript::ensure_music_window_visible_background();
    }

    let pid = find_music_pid()
        .ok_or_else(|| AxPlayError::Other("Music.app process not found".to_string()))?;
    let app = unsafe { CfRef::from_owned(AXUIElementCreateApplication(pid)) }
        .ok_or_else(|| AxPlayError::Other("Failed to create AXUIElement for Music.app".to_string()))?;
    unsafe { AXUIElementSetMessagingTimeout(app.as_ptr(), 0.45) };

    let norm_target = normalize_title(expected_title);
    let norm_artist = normalize_title(expected_artist);
    let deadline = Instant::now() + Duration::from_millis(4500);

    loop {
        if cancel_gen.load(Ordering::Acquire) != my_gen {
            return Err(AxPlayError::Cancelled);
        }
        if enforce_focus_guard && applescript::is_music_frontmost() {
            return Err(AxPlayError::FocusStolen);
        }

        for win in collect_candidate_windows(app.as_ptr()) {
            if let Some(trigger) = try_trigger_in_window(
                app.as_ptr(),
                win.as_ptr(),
                &norm_target,
                &norm_artist,
                expected_duration_ms,
                music_already_active,
                stage_only,
                enforce_focus_guard,
                cancel_gen,
                my_gen,
            )? {
                return Ok(trigger);
            }
        }

        if Instant::now() >= deadline {
            return Err(AxPlayError::Other(format!(
                "Timed out waiting for '{expected_title}' row in Music.app"
            )));
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn collect_menu_items_recursive(menu: AXUIElementRef, out: &mut Vec<CfRef>, depth: usize) {
    if depth > 4 {
        return;
    }
    for item in ax_children(menu) {
        if ax_role(item.as_ptr()).as_deref() != Some("AXMenuItem") {
            continue;
        }
        if let Some(cloned) = unsafe { CfRef::from_borrowed(item.as_ptr()) } {
            out.push(cloned);
        }
        for child in ax_children(item.as_ptr()) {
            if ax_role(child.as_ptr()).as_deref() == Some("AXMenu") {
                collect_menu_items_recursive(child.as_ptr(), out, depth + 1);
            }
        }
    }
}

fn find_open_menus(
    app: AXUIElementRef,
    win: AXUIElementRef,
    container: AXUIElementRef,
    row: AXUIElementRef,
    more_btn: Option<AXUIElementRef>,
) -> Vec<CfRef> {
    let mut menus = Vec::new();
    if let Some(btn) = more_btn {
        find_menus_bounded(btn, &mut menus, 0, 4);
    }
    if menus.is_empty() {
        find_menus_bounded(row, &mut menus, 0, 4);
    }
    if menus.is_empty() {
        find_menus_bounded(container, &mut menus, 0, 3);
    }
    if menus.is_empty() {
        find_menus_bounded(win, &mut menus, 0, 5);
    }
    if menus.is_empty() {
        for ch in ax_children(app) {
            if ax_role(ch.as_ptr()).as_deref() == Some("AXMenu") {
                menus.push(ch);
            }
        }
    }
    menus
}

fn collect_sheet_text(el: AXUIElementRef, out: &mut Vec<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    for attr in ["AXValue", "AXTitle", "AXDescription"] {
        if let Some(s) = ax_attr_string(el, attr) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_ascii_lowercase());
            }
        }
    }
    for child in ax_children(el) {
        collect_sheet_text(child.as_ptr(), out, depth + 1);
    }
}

fn is_duplicate_prompt_text(texts: &[String]) -> bool {
    texts.iter().any(|t| {
        t.contains("duplicate")
            || t.contains("already in the playlist")
            || t.contains("skip them")
    })
}

/// Dismisses Music.app's "There are duplicates being added to the playlist" modal sheet via Skip/Cancel.
fn dismiss_duplicate_playlist_sheet(win: AXUIElementRef) -> bool {
    let mut candidates = ax_attr_array(win, "AXSheets");
    for ch in ax_children(win) {
        if matches!(ax_role(ch.as_ptr()).as_deref(), Some("AXSheet" | "AXDialog")) {
            candidates.push(ch);
        }
    }
    for sheet in candidates {
        let mut texts = Vec::new();
        collect_sheet_text(sheet.as_ptr(), &mut texts, 0);
        if !is_duplicate_prompt_text(&texts) {
            continue;
        }
        let mut buttons = Vec::new();
        find_all_by_role_bounded(sheet.as_ptr(), "AXButton", &mut buttons, 0, 5);
        let mut skip_btn: Option<CfRef> = None;
        let mut cancel_btn: Option<CfRef> = None;
        for btn in buttons {
            let title = ax_title(btn.as_ptr()).unwrap_or_default().trim().to_ascii_lowercase();
            let desc = ax_desc(btn.as_ptr()).unwrap_or_default().trim().to_ascii_lowercase();
            if title == "skip" || desc == "skip" {
                skip_btn = Some(btn);
                break;
            }
            if (title == "cancel" || desc == "cancel") && cancel_btn.is_none() {
                cancel_btn = Some(btn);
            }
        }
        if let Some(btn) = skip_btn.or(cancel_btn) {
            unsafe { AXUIElementSetMessagingTimeout(btn.as_ptr(), 0.2) };
            let _ = ax_perform(btn.as_ptr(), "AXPress");
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn try_trigger_in_window(
    app: AXUIElementRef,
    win: AXUIElementRef,
    norm_target: &str,
    norm_artist: &str,
    expected_duration_ms: u64,
    music_already_active: bool,
    stage_only: bool,
    enforce_focus_guard: bool,
    active_gen: &AtomicU64,
    my_gen: u64,
) -> Result<Option<CatalogPlayTrigger>, AxPlayError> {
    let _ = dismiss_duplicate_playlist_sheet(win);
    let Some(table) = find_track_container_fast(win) else {
        return Ok(None);
    };

    let candidate_rows = extract_candidate_rows(table.as_ptr());
    if candidate_rows.is_empty() {
        return Ok(None);
    }

    let mut matched_row: Option<CfRef> = None;
    let mut best_score = 0i32;
    let mut playable_row_count = 0usize;

    for row in &candidate_rows {
        let mut info = RowTextInfo::default();
        collect_row_info(row.as_ptr(), &mut info, 0);
        if info.has_interactive_controls || !info.durations_ms.is_empty() {
            playable_row_count += 1;
        }
        let row_score = score_track_row(&info, norm_target, norm_artist, expected_duration_ms);
        if row_score > best_score {
            best_score = row_score;
            matched_row = unsafe { CfRef::from_borrowed(row.as_ptr()) };
        }
    }

    if best_score < 60 {
        return Ok(None);
    }

    let Some(row) = matched_row else {
        return Ok(None);
    };

    // Single-track release (even when a "Disc 1" divider row is present): header Play is 1 click with no popup menu.
    if !stage_only && playable_row_count == 1 {
        let mut buttons = Vec::new();
        find_all_by_role_bounded(win, "AXButton", &mut buttons, 0, 8);
        for btn in buttons {
            if classify_header_play_button(
                ax_identifier(btn.as_ptr()).as_deref(),
                ax_title(btn.as_ptr()).as_deref(),
                ax_desc(btn.as_ptr()).as_deref(),
            ) && ax_perform(btn.as_ptr(), "AXPress") == 0
            {
                return Ok(Some(CatalogPlayTrigger::StartedDirect));
            }
        }
    }

    let _ = ax_perform(row.as_ptr(), "AXScrollToVisible");
    let _ = ax_set_selected(row.as_ptr());

    let mut row_buttons = Vec::new();
    find_all_by_role_bounded(row.as_ptr(), "AXButton", &mut row_buttons, 0, 5);

    if !stage_only {
        for btn in &row_buttons {
            if classify_row_button(
                ax_identifier(btn.as_ptr()).as_deref(),
                ax_title(btn.as_ptr()).as_deref(),
                ax_desc(btn.as_ptr()).as_deref(),
            ) == RowButtonKind::Play
                && ax_perform(btn.as_ptr(), "AXPress") == 0
            {
                return Ok(Some(CatalogPlayTrigger::StartedDirect));
            }
        }
    }

    let mut more_btn: Option<CfRef> = None;
    let mut trailing_other_btn: Option<CfRef> = None;
    for btn in row_buttons {
        match classify_row_button(
            ax_identifier(btn.as_ptr()).as_deref(),
            ax_title(btn.as_ptr()).as_deref(),
            ax_desc(btn.as_ptr()).as_deref(),
        ) {
            RowButtonKind::More => {
                more_btn = Some(btn);
                break;
            }
            RowButtonKind::Other => {
                trailing_other_btn = Some(btn);
            }
            RowButtonKind::Favorite | RowButtonKind::Play => {}
        }
    }
    if more_btn.is_none() {
        more_btn = trailing_other_btn;
    }

    if let Some(ref btn) = more_btn {
        // Short messaging timeout is critical: Music.app's More button blocks AXPress
        // while displaying its popup menu, so 0.08s prevents blocking the caller for 250-1500ms.
        unsafe { AXUIElementSetMessagingTimeout(btn.as_ptr(), 0.08) };
        let _ = ax_perform(btn.as_ptr(), "AXPress");
    } else if ax_actions(row.as_ptr()).iter().any(|a| a == "AXShowMenu") {
        let _ = ax_perform(row.as_ptr(), "AXShowMenu");
    } else if ax_actions(table.as_ptr()).iter().any(|a| a == "AXShowMenu") {
        let _ = ax_perform(table.as_ptr(), "AXShowMenu");
    } else if !stage_only {
        let row_acts = ax_actions(row.as_ptr());
        if row_acts.iter().any(|a| a == "AXConfirm") && ax_perform(row.as_ptr(), "AXConfirm") == 0 {
            return Ok(Some(CatalogPlayTrigger::StartedDirect));
        }
        if row_acts.iter().any(|a| a == "AXPress") && ax_perform(row.as_ptr(), "AXPress") == 0 {
            return Ok(Some(CatalogPlayTrigger::StartedDirect));
        }
        return Err(AxPlayError::Other(
            "Could not find 'More' button or context menu on Music.app track row".to_string(),
        ));
    } else {
        return Err(AxPlayError::Other(
            "Could not find 'More' button or context menu on Music.app track row".to_string(),
        ));
    }

    let mut play_item: Option<CfRef> = None;
    let mut play_next_item: Option<CfRef> = None;
    let mut expanded_playlist_submenu = false;

    for attempt in 0..90 {
        if active_gen.load(Ordering::Acquire) != my_gen {
            if let Some(ref btn) = more_btn {
                let _ = ax_perform(btn.as_ptr(), "AXCancel");
            }
            let _ = ax_perform(win, "AXCancel");
            return Err(AxPlayError::Cancelled);
        }
        if enforce_focus_guard && applescript::is_music_frontmost() {
            if let Some(ref btn) = more_btn {
                let _ = ax_perform(btn.as_ptr(), "AXCancel");
            }
            let _ = ax_perform(win, "AXCancel");
            return Err(AxPlayError::FocusStolen);
        }

        let menus = find_open_menus(
            app,
            win,
            table.as_ptr(),
            row.as_ptr(),
            more_btn.as_ref().map(|b| b.as_ptr()),
        );
        let mut playlist_submenu_item: Option<CfRef> = None;

        for menu in &menus {
            let mut items = Vec::new();
            collect_menu_items_recursive(menu.as_ptr(), &mut items, 0);
            for item in items {
                let title = ax_title(item.as_ptr()).unwrap_or_default();
                let id = ax_identifier(item.as_ptr());
                match classify_menu_item(&title, id.as_deref(), TEMP_PLAYLIST_NAME) {
                    MenuItemKind::AddToTempPlaylist => {
                        unsafe { AXUIElementSetMessagingTimeout(item.as_ptr(), 0.25) };
                        if ax_perform(item.as_ptr(), "AXPress") == 0 {
                            std::thread::sleep(Duration::from_millis(90));
                            let _ = dismiss_duplicate_playlist_sheet(win);
                            return Ok(Some(CatalogPlayTrigger::AddedToTempPlaylist));
                        }
                    }
                    MenuItemKind::AddToPlaylistSubmenu => {
                        playlist_submenu_item = Some(item);
                    }
                    MenuItemKind::PlayNow => {
                        play_item = Some(item);
                    }
                    MenuItemKind::PlayNext => {
                        play_next_item = Some(item);
                    }
                    MenuItemKind::Other => {}
                }
            }
        }

        // Expand "Add to Playlist" submenu immediately once seen so TEMP_PLAYLIST_NAME materializes fast.
        if !expanded_playlist_submenu {
            if let Some(ref sub_item) = playlist_submenu_item {
                expanded_playlist_submenu = true;
                unsafe { AXUIElementSetMessagingTimeout(sub_item.as_ptr(), 0.08) };
                let _ = ax_perform(sub_item.as_ptr(), "AXPress");
            }
        }

        // Fallback if temp playlist submenu entry didn't appear after ~480ms
        if !stage_only && attempt >= 40 {
            if let Some(ref item) = play_item {
                if ax_perform(item.as_ptr(), "AXPress") == 0 {
                    return Ok(Some(CatalogPlayTrigger::StartedDirect));
                }
            }
            if music_already_active {
                if let Some(ref item) = play_next_item {
                    if ax_perform(item.as_ptr(), "AXPress") == 0 {
                        return Ok(Some(CatalogPlayTrigger::QueuedPlayNext));
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(12));
    }

    if let Some(ref btn) = more_btn {
        let _ = ax_perform(btn.as_ptr(), "AXCancel");
    }
    let _ = ax_perform(win, "AXCancel");
    Err(AxPlayError::Other(
        "Opened More menu in Music.app but could not trigger playback".to_string(),
    ))
}

fn find_first_matching_bounded<F>(
    root: AXUIElementRef,
    depth: usize,
    max_depth: usize,
    pred: &F,
) -> Option<CfRef>
where
    F: Fn(AXUIElementRef) -> bool,
{
    if depth > max_depth {
        return None;
    }
    if pred(root) {
        return unsafe { CfRef::from_borrowed(root) };
    }
    let role = ax_role(root).unwrap_or_default();
    if depth > 3 && matches!(role.as_str(), "AXTable" | "AXOutline") {
        return None;
    }
    for child in ax_children(root) {
        if let Some(hit) = find_first_matching_bounded(child.as_ptr(), depth + 1, max_depth, pred) {
            return Some(hit);
        }
    }
    None
}

fn select_sidebar_search_row(win: AXUIElementRef) -> bool {
    let Some(outline) = find_first_matching_bounded(win, 0, 6, &|el| {
        ax_role(el).as_deref() == Some("AXOutline")
    }) else {
        return false;
    };
    for row in ax_children(outline.as_ptr()) {
        if ax_role(row.as_ptr()).as_deref() != Some("AXRow") {
            continue;
        }
        let mut texts = Vec::new();
        for cell in ax_children(row.as_ptr()) {
            for item in ax_children(cell.as_ptr()) {
                if let Some(v) = ax_attr_string(item.as_ptr(), "AXValue")
                    .or_else(|| ax_desc(item.as_ptr()))
                {
                    texts.push(v);
                }
            }
        }
        if texts.iter().any(|t| t.trim().eq_ignore_ascii_case("search")) {
            return ax_set_selected(row.as_ptr()) == 0;
        }
    }
    false
}

fn collect_search_lockups(root: AXUIElementRef, out: &mut Vec<CfRef>, depth: usize) {
    if depth > 8 {
        return;
    }
    if let Some(id) = ax_identifier(root) {
        if id.contains("Music.shelfItem.TrackLockup[")
            || id.contains("Music.shelfItem.TopSearchLockup[")
        {
            if let Some(cloned) = unsafe { CfRef::from_borrowed(root) } {
                out.push(cloned);
            }
            return;
        }
    }
    for child in ax_children(root) {
        collect_search_lockups(child.as_ptr(), out, depth + 1);
    }
}

fn extract_lockup_id(ax_id: &str) -> Option<u64> {
    let start = ax_id.find("[id=")? + 4;
    let digits: String = ax_id[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

fn score_search_lockup(
    ax_id: &str,
    title_attr: &str,
    expected_catalog_id: Option<u64>,
    norm_target: &str,
    norm_artist: &str,
) -> i32 {
    if let (Some(want_id), Some(got_id)) = (expected_catalog_id, extract_lockup_id(ax_id)) {
        if want_id == got_id {
            return 1_000;
        }
    }

    let is_song_lockup = ax_id.contains("TrackLockup") || title_attr.contains(", Song");
    if !is_song_lockup {
        return 0;
    }

    let cleaned = title_attr.replace(", Song", "");
    let (cand_title, cand_artist) = cleaned
        .split_once(',')
        .map(|(a, b)| (a.trim(), b.trim()))
        .unwrap_or((cleaned.trim(), ""));

    let nt = normalize_title(cand_title);
    if nt.is_empty() {
        return 0;
    }
    let mut score = if nt == norm_target {
        100
    } else if nt.len() >= 3
        && norm_target.len() >= 3
        && (nt.contains(norm_target) || norm_target.contains(&nt))
    {
        60
    } else {
        return 0;
    };

    let na = normalize_title(cand_artist);
    if !norm_artist.is_empty()
        && !na.is_empty()
        && (na.contains(norm_artist) || norm_artist.contains(&na))
    {
        score += 30;
    }
    if ax_id.contains("TopSearchLockup") {
        score += 5;
    }
    score
}

/// Controls Music.app's native Search UI in the background without stealing focus.
/// Useful both as an offline/403 catalog search fallback and direct TrackLockup playback trigger.
pub fn search_catalog_lockup_play_blocking(
    query: &str,
    expected_title: &str,
    expected_artist: &str,
    expected_catalog_id: Option<u64>,
    active_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    if !is_process_trusted() {
        return Err(AxPlayError::NotTrusted);
    }

    let _focus_guard = applescript::FocusGuard::enter();
    applescript::ensure_music_window_visible_background();

    let pid = find_music_pid()
        .ok_or_else(|| AxPlayError::Other("Music.app process not found".to_string()))?;
    let app = unsafe { CfRef::from_owned(AXUIElementCreateApplication(pid)) }
        .ok_or_else(|| AxPlayError::Other("Failed to create AXUIElement for Music.app".to_string()))?;
    unsafe { AXUIElementSetMessagingTimeout(app.as_ptr(), 0.45) };

    let windows = collect_candidate_windows(app.as_ptr());
    let win = windows
        .first()
        .ok_or_else(|| AxPlayError::Other("No Music.app window available for background search".to_string()))?;

    if !select_sidebar_search_row(win.as_ptr()) {
        // Fallback: trigger View -> Find via MenuBar if sidebar is hidden/collapsed.
        if let Some(mb) = ax_attr(app.as_ptr(), "AXMenuBar") {
            if let Some(find_item) = find_first_matching_bounded(mb.as_ptr(), 0, 5, &|el| {
                ax_role(el).as_deref() == Some("AXMenuItem")
                    && ax_title(el)
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("Find"))
            }) {
                let _ = ax_perform(find_item.as_ptr(), "AXPress");
            }
        }
    }

    let mut sf: Option<CfRef> = None;
    for _ in 0..16 {
        if active_gen.load(Ordering::Acquire) != my_gen {
            return Err(AxPlayError::Cancelled);
        }
        sf = find_first_matching_bounded(win.as_ptr(), 0, 8, &|el| {
            ax_attr_string(el, "AXSubrole").as_deref() == Some("AXSearchField")
                && ax_identifier(el).as_deref() != Some("filterField")
        });
        if sf.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let sf = sf.ok_or_else(|| {
        AxPlayError::Other("Could not locate Music.app global AXSearchField".to_string())
    })?;

    if let Some(scope_group) = find_first_matching_bounded(win.as_ptr(), 0, 8, &|el| {
        ax_identifier(el).as_deref() == Some("UIA.Music.Search.Scope")
    }) {
        for btn in ax_children(scope_group.as_ptr()) {
            if ax_desc(btn.as_ptr())
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("Apple Music"))
            {
                let _ = ax_perform(btn.as_ptr(), "AXPress");
                break;
            }
        }
    }

    let _ = ax_set_bool(sf.as_ptr(), "AXFocused");
    if ax_set_string(sf.as_ptr(), "AXValue", query) != 0 {
        return Err(AxPlayError::Other("Failed to set AXValue on Music.app search field".to_string()));
    }
    let _ = applescript::post_return_to_pid(pid);
    let _ = ax_perform(sf.as_ptr(), "AXConfirm");
    std::thread::sleep(Duration::from_millis(140));

    let norm_target = normalize_title(expected_title);
    let norm_artist = normalize_title(expected_artist);
    let deadline = Instant::now() + Duration::from_millis(5500);

    loop {
        if active_gen.load(Ordering::Acquire) != my_gen {
            return Err(AxPlayError::Cancelled);
        }

        if let Some(page) = find_first_matching_bounded(win.as_ptr(), 0, 7, &|el| {
            ax_identifier(el)
                .as_deref()
                .is_some_and(|id| id.starts_with("Music.page"))
        }) {
            let mut lockups = Vec::new();
            collect_search_lockups(page.as_ptr(), &mut lockups, 0);

            let mut best_el: Option<CfRef> = None;
            let mut best_score = 0i32;
            for item in lockups {
                let id = ax_identifier(item.as_ptr()).unwrap_or_default();
                let title = ax_title(item.as_ptr()).unwrap_or_default();
                let score = score_search_lockup(
                    &id,
                    &title,
                    expected_catalog_id,
                    &norm_target,
                    &norm_artist,
                );
                if score > best_score {
                    best_score = score;
                    best_el = Some(item);
                }
            }

            if best_score >= 60 {
                if let Some(target) = best_el {
                    if ax_perform(target.as_ptr(), "AXPress") == 0 {
                        return Ok(CatalogPlayTrigger::StartedDirect);
                    }
                }
            }
        }

        if Instant::now() >= deadline {
            return Err(AxPlayError::Other(format!(
                "Timed out waiting for '{expected_title}' in Music.app search results"
            )));
        }
        std::thread::sleep(Duration::from_millis(45));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_strictly() {
        assert_eq!(parse_duration_ms_from_text("3:39"), Some(219_000));
        assert_eq!(parse_duration_ms_from_text("1:02:05"), Some(3_725_000));
        assert_eq!(parse_duration_ms_from_text("-1:20"), None);
        assert_eq!(parse_duration_ms_from_text("2026"), None);
        assert_eq!(parse_duration_ms_from_text("3:75"), None);
    }

    #[test]
    fn scores_rows_ignoring_disc_dividers_and_disambiguating_by_duration() {
        let divider = RowTextInfo {
            title_candidates: vec!["Disc 1".to_string()],
            artist_candidates: vec![],
            durations_ms: vec![],
            has_interactive_controls: false,
        };
        assert_eq!(score_track_row(&divider, "disc 1", "", 0), 0);

        let radio_edit = RowTextInfo {
            title_candidates: vec!["Sports car".to_string()],
            artist_candidates: vec!["Tate McRae".to_string()],
            durations_ms: vec![167_000],
            has_interactive_controls: true,
        };
        let extended = RowTextInfo {
            title_candidates: vec!["Sports car".to_string()],
            artist_candidates: vec!["Tate McRae".to_string()],
            durations_ms: vec![240_000],
            has_interactive_controls: true,
        };
        assert!(
            score_track_row(&radio_edit, "sports car", "tate mcrae", 167_500)
                > score_track_row(&extended, "sports car", "tate mcrae", 167_500)
        );
    }

    #[test]
    fn classifies_buttons_by_identifier_and_locale_independent_hints() {
        assert_eq!(
            classify_row_button(Some("actionButton"), None, Some("Weitere Optionen")),
            RowButtonKind::More
        );
        assert_eq!(
            classify_row_button(Some("favoriteBtn"), None, Some("Favorit")),
            RowButtonKind::Favorite
        );
        assert_eq!(
            classify_row_button(None, None, Some("Play")),
            RowButtonKind::Play
        );
        assert_eq!(
            classify_row_button(None, None, Some("Play Next")),
            RowButtonKind::Other
        );
        assert!(classify_header_play_button(Some("play"), Some("Reproducir"), Some("reproducir")));
        assert!(classify_header_play_button(Some("playBtn"), Some("Play"), Some("play")));
    }

    #[test]
    fn scores_search_lockups_by_id_or_title_and_artist() {
        assert_eq!(
            score_search_lockup(
                "Music.shelfItem.TrackLockup[id=697195462,parentId=track-section-song]",
                "One More Time, Daft Punk",
                Some(697195462),
                "one more time",
                "daft punk",
            ),
            1000
        );
        assert!(
            score_search_lockup(
                "Music.shelfItem.TrackLockup[id=697195462,parentId=track-section-song]",
                "One More Time, Daft Punk",
                None,
                "one more time",
                "daft punk",
            ) >= 130
        );
        assert_eq!(
            score_search_lockup(
                "Music.shelfItem.SquareLockup[id=697194953,parentId=square-section-album]",
                "Discovery, Daft Punk",
                None,
                "discovery",
                "daft punk",
            ),
            0
        );
    }

    #[test]
    fn classifies_menu_items_and_temp_playlist() {
        assert_eq!(
            classify_menu_item("zzzSpotAppleCache", None, TEMP_PLAYLIST_NAME),
            MenuItemKind::AddToTempPlaylist
        );
        assert_eq!(
            classify_menu_item("Add to Playlist", None, TEMP_PLAYLIST_NAME),
            MenuItemKind::AddToPlaylistSubmenu
        );
        assert_eq!(
            classify_menu_item("Play Next", None, TEMP_PLAYLIST_NAME),
            MenuItemKind::PlayNext
        );
    }

    #[test]
    fn detects_duplicate_playlist_prompt_text() {
        assert!(is_duplicate_prompt_text(&[
            "there are duplicates being added to the playlist. would you like to add the duplicates or skip them?".to_string()
        ]));
        assert!(!is_duplicate_prompt_text(&["normal album page".to_string()]));
    }
}
