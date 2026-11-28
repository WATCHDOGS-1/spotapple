use std::ffi::CString;
use std::sync::OnceLock;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommand {
    ToggleSync,
    ShowSpotify,
    OpenMusic,
    ArrangeWindows,
    GrantAccessibility,
    AccessibilityGranted,
    RefreshLibrary,
    Quit,
}

static CMD_TX: OnceLock<UnboundedSender<UiCommand>> = OnceLock::new();

extern "C" {
    fn spotapple_run_app(cb: extern "C" fn(i32));
    fn spotapple_set_status(status_utf8: *const i8, sync_enabled: bool);
    fn spotapple_prompt_accessibility() -> bool;
    fn spotapple_open_accessibility_settings();
    fn spotapple_show_accessibility_guide();
    fn spotapple_is_adhoc_signed() -> bool;
    fn spotapple_menubar_is_ready() -> bool;
    fn spotapple_terminate();
    fn spotapple_activate_pid(pid: i32);
}

extern "C" fn on_menu_action(action: i32) {
    let cmd = match action {
        1 => UiCommand::ToggleSync,
        2 => UiCommand::ShowSpotify,
        3 => UiCommand::OpenMusic,
        4 => UiCommand::Quit,
        5 => UiCommand::GrantAccessibility,
        6 => UiCommand::AccessibilityGranted,
        7 => UiCommand::RefreshLibrary,
        8 => UiCommand::ArrangeWindows,
        _ => return,
    };
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(cmd);
    }
}

pub fn run_app_loop(tx: UnboundedSender<UiCommand>) {
    let _ = CMD_TX.set(tx);
    unsafe { spotapple_run_app(on_menu_action) };
}

pub fn set_status(text: &str, sync_enabled: bool) {
    if let Ok(c) = CString::new(text) {
        unsafe { spotapple_set_status(c.as_ptr(), sync_enabled) };
    }
}

pub fn prompt_accessibility() -> bool {
    unsafe { spotapple_prompt_accessibility() }
}

pub fn open_accessibility_settings() {
    unsafe { spotapple_open_accessibility_settings() };
}

pub fn show_accessibility_guide() {
    unsafe { spotapple_show_accessibility_guide() };
}

pub fn is_adhoc_signed() -> bool {
    unsafe { spotapple_is_adhoc_signed() }
}

pub fn is_ready() -> bool {
    unsafe { spotapple_menubar_is_ready() }
}

pub fn accessibility_needed_status() -> &'static str {
    if is_adhoc_signed() {
        "⚠ Enable Accessibility (- then + SpotApple.app)"
    } else {
        "⚠ Enable Accessibility once in System Settings"
    }
}

pub fn terminate_app() {
    unsafe { spotapple_terminate() };
}

pub fn activate_pid(pid: u32) {
    if pid > 0 {
        unsafe { spotapple_activate_pid(pid as i32) };
    }
}
