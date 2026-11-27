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
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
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
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32)
        -> AXError;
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
            Some(
                CStr::from_ptr(buf.as_ptr())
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

fn ax_children(el: AXUIElementRef) -> Vec<CfRef> {
    let Some(arr) = ax_attr(el, "AXChildren") else {
        return Vec::new();
    };
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return Vec::new();
        }
        let n = CFArrayGetCount(arr.as_ptr());
        let mut out = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            if let Some(child) = CfRef::from_borrowed(CFArrayGetValueAtIndex(arr.as_ptr(), i)) {
                out.push(child);
            }
        }
        out
    }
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
    if ax_attr_string(root, "AXRole").as_deref() == Some(target_role) {
        if let Some(retained) = unsafe { CfRef::from_borrowed(root) } {
            out.push(retained);
        }
    }
    for child in ax_children(root) {
        find_all_by_role_bounded(child.as_ptr(), target_role, out, depth + 1, max_depth);
    }
}

fn find_track_table_fast(win: AXUIElementRef) -> Option<CfRef> {
    let mut queue: VecDeque<(CfRef, usize)> = VecDeque::new();
    let root = unsafe { CfRef::from_borrowed(win)? };
    queue.push_back((root, 0));

    while let Some((node, depth)) = queue.pop_front() {
        let role = ax_attr_string(node.as_ptr(), "AXRole").unwrap_or_default();
        if role == "AXOutline" {
            continue;
        }
        if role == "AXGroup"
            && ax_attr_string(node.as_ptr(), "AXDescription").as_deref() == Some("Mini Player")
        {
            continue;
        }
        if role == "AXTable" {
            return Some(node);
        }
        if depth < 7 {
            for child in ax_children(node.as_ptr()) {
                queue.push_back((child, depth + 1));
            }
        }
    }
    None
}

fn collect_texts(root: AXUIElementRef, out: &mut Vec<String>, depth: usize) {
    if depth > 6 {
        return;
    }
    for attr in ["AXValue", "AXTitle", "AXDescription"] {
        if let Some(s) = ax_attr_string(root, attr) {
            if !s.is_empty() {
                out.push(s);
            }
        }
    }
    for child in ax_children(root) {
        collect_texts(child.as_ptr(), out, depth + 1);
    }
}

fn ax_perform(el: AXUIElementRef, action_name: &str) -> AXError {
    let Some(action) = cf_str(action_name) else {
        return -1;
    };
    unsafe { AXUIElementPerformAction(el, action.as_ptr()) }
}

fn ax_set_selected(el: AXUIElementRef) -> AXError {
    let Some(attr) = cf_str("AXSelected") else {
        return -1;
    };
    unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), kCFBooleanTrue) }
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

#[derive(Debug)]
pub enum AxPlayError {
    NotTrusted,
    Cancelled,
    Other(String),
}

impl std::fmt::Display for AxPlayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotTrusted => write!(f, "Accessibility permission not granted for SpotApple"),
            Self::Cancelled => write!(f, "Cancelled by newer track change"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

fn collect_candidate_windows(app: AXUIElementRef) -> Vec<CfRef> {
    let mut out = Vec::new();
    if let Some(windows) = ax_attr(app, "AXWindows") {
        let win_count = unsafe {
            if CFGetTypeID(windows.as_ptr()) == CFArrayGetTypeID() {
                CFArrayGetCount(windows.as_ptr())
            } else {
                0
            }
        };
        for i in 0..win_count {
            if let Some(w) = unsafe { CfRef::from_borrowed(CFArrayGetValueAtIndex(windows.as_ptr(), i)) } {
                out.push(w);
            }
        }
    }
    for attr in ["AXMainWindow", "AXFocusedWindow"] {
        if let Some(w) = ax_attr(app, attr) {
            out.push(w);
        }
    }
    if out.is_empty() {
        for ch in ax_children(app) {
            if ax_attr_string(ch.as_ptr(), "AXRole").as_deref() == Some("AXWindow") {
                out.push(ch);
            }
        }
    }
    out
}

pub fn trigger_catalog_play_blocking(
    expected_title: &str,
    expected_artist: &str,
    music_already_active: bool,
    active_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    run_catalog_row_action(
        expected_title,
        expected_artist,
        music_already_active,
        false,
        active_gen,
        my_gen,
    )
}

pub fn stage_catalog_track_blocking(
    expected_title: &str,
    expected_artist: &str,
    stage_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    run_catalog_row_action(
        expected_title,
        expected_artist,
        false,
        true,
        stage_gen,
        my_gen,
    )
}

fn run_catalog_row_action(
    expected_title: &str,
    expected_artist: &str,
    music_already_active: bool,
    stage_only: bool,
    cancel_gen: &AtomicU64,
    my_gen: u64,
) -> Result<CatalogPlayTrigger, AxPlayError> {
    if !is_process_trusted() {
        return Err(AxPlayError::NotTrusted);
    }

    applescript::ensure_music_window_visible_background();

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

        for win in collect_candidate_windows(app.as_ptr()) {
            if let Some(trigger) = try_trigger_in_window(
                win.as_ptr(),
                &norm_target,
                &norm_artist,
                music_already_active,
                stage_only,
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

fn try_trigger_in_window(
    win: AXUIElementRef,
    norm_target: &str,
    norm_artist: &str,
    music_already_active: bool,
    stage_only: bool,
    active_gen: &AtomicU64,
    my_gen: u64,
) -> Result<Option<CatalogPlayTrigger>, AxPlayError> {
    let Some(table) = find_track_table_fast(win) else {
        return Ok(None);
    };

    let table_rows: Vec<CfRef> = ax_children(table.as_ptr())
        .into_iter()
        .filter(|r| {
            ax_attr_string(r.as_ptr(), "AXRole").as_deref() == Some("AXRow")
                && ax_attr_string(r.as_ptr(), "AXSubrole").as_deref() == Some("AXTableRow")
        })
        .collect();

    if table_rows.is_empty() {
        return Ok(None);
    }

    let mut matched_row: Option<CfRef> = None;
    let mut best_score = 0i32;

    for row in &table_rows {
        let mut texts = Vec::new();
        collect_texts(row.as_ptr(), &mut texts, 0);
        let mut row_score = 0i32;
        let mut has_exact_title = false;
        let mut has_partial_title = false;
        let mut has_artist = false;

        for t in &texts {
            let nt = normalize_title(t);
            if nt.is_empty() {
                continue;
            }
            if nt == norm_target {
                has_exact_title = true;
            } else if nt.contains(norm_target) || norm_target.contains(&nt) {
                has_partial_title = true;
            }
            if !norm_artist.is_empty() && (nt.contains(norm_artist) || norm_artist.contains(&nt)) {
                has_artist = true;
            }
        }

        if has_exact_title {
            row_score += 100;
        } else if has_partial_title {
            row_score += 60;
        }
        if has_artist {
            row_score += 20;
        }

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

    if !stage_only && table_rows.len() == 1 {
        let mut buttons = Vec::new();
        find_all_by_role_bounded(win, "AXButton", &mut buttons, 0, 5);
        for btn in buttons {
            if ax_attr_string(btn.as_ptr(), "AXTitle").as_deref() == Some("Play")
                && ax_attr_string(btn.as_ptr(), "AXDescription").as_deref() == Some("play")
                && ax_perform(btn.as_ptr(), "AXPress") == 0
            {
                return Ok(Some(CatalogPlayTrigger::StartedDirect));
            }
        }
    }

    let _ = ax_perform(row.as_ptr(), "AXScrollToVisible");
    let _ = ax_set_selected(row.as_ptr());

    let mut row_buttons = Vec::new();
    find_all_by_role_bounded(row.as_ptr(), "AXButton", &mut row_buttons, 0, 4);

    if !stage_only {
        for btn in &row_buttons {
            if ax_attr_string(btn.as_ptr(), "AXDescription").as_deref() == Some("Play")
                && ax_perform(btn.as_ptr(), "AXPress") == 0
            {
                return Ok(Some(CatalogPlayTrigger::StartedDirect));
            }
        }
    }

    let more_btn = row_buttons
        .into_iter()
        .find(|b| ax_attr_string(b.as_ptr(), "AXDescription").as_deref() == Some("More"))
        .ok_or_else(|| AxPlayError::Other("Could not find 'More' button on Music.app track row".to_string()))?;

    // Short messaging timeout is critical: Music.app's More button blocks AXPress
    // while displaying its popup menu, so 0.08s prevents blocking the caller for 250-1500ms.
    unsafe { AXUIElementSetMessagingTimeout(more_btn.as_ptr(), 0.08) };
    let _ = ax_perform(more_btn.as_ptr(), "AXPress");

    let mut play_item: Option<CfRef> = None;
    let mut play_next_item: Option<CfRef> = None;

    for attempt in 0..90 {
        if active_gen.load(Ordering::Acquire) != my_gen {
            let _ = ax_perform(more_btn.as_ptr(), "AXCancel");
            return Err(AxPlayError::Cancelled);
        }

        let mut menus = Vec::new();
        find_all_by_role_bounded(more_btn.as_ptr(), "AXMenu", &mut menus, 0, 4);
        if menus.is_empty() {
            find_all_by_role_bounded(row.as_ptr(), "AXMenu", &mut menus, 0, 4);
        }

        for menu in menus {
            for item in ax_children(menu.as_ptr()) {
                if ax_attr_string(item.as_ptr(), "AXRole").as_deref() != Some("AXMenuItem") {
                    continue;
                }
                let title = ax_attr_string(item.as_ptr(), "AXTitle").unwrap_or_default();
                if title == TEMP_PLAYLIST_NAME {
                    unsafe { AXUIElementSetMessagingTimeout(item.as_ptr(), 0.25) };
                    if ax_perform(item.as_ptr(), "AXPress") == 0 {
                        return Ok(Some(CatalogPlayTrigger::AddedToTempPlaylist));
                    }
                } else if title == "Play" || title == "Play Now" {
                    play_item = Some(item);
                } else if title == "Play Next" {
                    play_next_item = Some(item);
                }
            }
        }

        // Fallback if temp playlist submenu entry didn't appear after ~540ms
        if !stage_only && attempt >= 45 {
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

    let _ = ax_perform(more_btn.as_ptr(), "AXCancel");
    Err(AxPlayError::Other(
        "Opened More menu in Music.app but could not trigger playback".to_string(),
    ))
}
