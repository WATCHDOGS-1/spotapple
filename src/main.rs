mod benchmark;
mod catalog;
mod cdp;
mod config;
mod library;
mod log;
mod macos;
mod normalize;
mod pipeline;
mod protocol;
mod sync;

use crate::catalog::CatalogResolver;
use crate::cdp::BrowserCommand;
use crate::config::{AuthCliAction, Config};
use crate::library::LibraryIndex;
use crate::macos::menubar::UiCommand;
use crate::macos::musickit;
use crate::macos::{applescript, ax, menubar};
use crate::sync::SyncEngine;
use std::io::Read;
use tokio::sync::mpsc;

fn handle_auth_cli_action(action: AuthCliAction) -> Result<bool, String> {
    match action {
        AuthCliAction::None => return Ok(false),
        AuthCliAction::PrintStatus => {
            let caps = musickit::probe_capabilities()?;
            println!("MusicKit entitlement present: {}", caps.has_musickit_entitlement);
            println!("MusicAuthorization status: {}", caps.music_authorization_status);
            println!(
                "MusicLibrary read available (macOS 14+): {} | write available on macOS: {}",
                caps.music_library_read_available, caps.music_library_write_available
            );
            println!(
                "SystemMusicPlayer available on macOS: {}",
                caps.system_music_player_available
            );
            println!(
                "Keychain Apple Music Developer Token: {}",
                if caps.has_developer_token { "configured" } else { "not configured" }
            );
            println!(
                "Keychain Apple Music User Token: {}",
                if caps.has_user_token { "configured" } else { "not configured" }
            );
        }
        AuthCliAction::SetDeveloperTokenStdin => {
            let token = read_secret_from_stdin()?;
            musickit::set_keychain_token(musickit::KEYCHAIN_ACCOUNT_DEVELOPER_TOKEN, &token)?;
            println!("Stored Apple Music Developer Token in macOS Keychain.");
        }
        AuthCliAction::SetUserTokenStdin => {
            let token = read_secret_from_stdin()?;
            musickit::set_keychain_token(musickit::KEYCHAIN_ACCOUNT_USER_TOKEN, &token)?;
            println!("Stored Apple Music User Token in macOS Keychain.");
        }
        AuthCliAction::ClearTokens => {
            musickit::delete_keychain_token(musickit::KEYCHAIN_ACCOUNT_DEVELOPER_TOKEN)?;
            musickit::delete_keychain_token(musickit::KEYCHAIN_ACCOUNT_USER_TOKEN)?;
            println!("Cleared stored Apple Music tokens from macOS Keychain.");
        }
    }
    Ok(true)
}

fn read_secret_from_stdin() -> Result<String, String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| format!("Failed to read token from stdin: {e}"))?;
    let trimmed = buf.trim().to_string();
    if trimmed.is_empty() {
        return Err("Empty token provided on stdin".to_string());
    }
    Ok(trimmed)
}

fn main() {
    let cfg = match Config::from_args_and_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Configuration error: {e}");
            std::process::exit(2);
        }
    };

    match handle_auth_cli_action(cfg.auth_cli_action) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            eprintln!("Auth command failed: {e}");
            std::process::exit(1);
        }
    }

    if cfg.benchmark {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Tokio runtime init failed");
        if let Err(e) = rt.block_on(benchmark::run_benchmark_suite(&cfg)) {
            eprintln!("Benchmark failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    log::init(cfg.log_path.clone(), cfg.verbose);

    let (ui_tx, ui_rx) = mpsc::unbounded_channel::<UiCommand>();

    let cfg_bg = cfg.clone();
    std::thread::Builder::new()
        .name("spotapple-rt".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Tokio runtime init failed");
            rt.block_on(run_backend(cfg_bg, ui_rx));
        })
        .expect("Failed to spawn SpotApple runtime thread");

    // Cocoa NSApplication must run on the OS main thread
    menubar::run_app_loop(ui_tx);
}

async fn run_backend(cfg: Config, mut ui_rx: mpsc::UnboundedReceiver<UiCommand>) {
    let caps = musickit::probe_capabilities().unwrap_or(musickit::MusicKitCapabilities {
        status: "unavailable".to_string(),
        has_musickit_entitlement: false,
        music_authorization_status: "unknown".to_string(),
        music_library_read_available: false,
        music_library_write_available: false,
        system_music_player_available: false,
        has_developer_token: false,
        has_user_token: false,
    });
    log::info(&format!(
        "SpotApple v1.0.0 | storefront={} | mode={} | window={}",
        cfg.country,
        if cfg.experimental_prefetch {
            "experimental-rolling-prefetch"
        } else {
            "legacy"
        },
        cfg.prefetch_window
    ));
    if cfg.experimental_prefetch {
        log::info(&format!(
            "[EXP-INIT] MusicKitEntitled={} | ApiCatalog={} | ApiStaging={} | AxFallback={:?}",
            caps.has_musickit_entitlement,
            caps.can_use_api_catalog(),
            caps.can_use_api_staging(),
            cfg.experimental_ax_fallback
        ));
    }

    menubar::set_status("Starting Apple Music & Spotify...", true);

    applescript::ensure_music_launched_background().await;
    let stale_pids = sync::load_temp_pids(&cfg.temp_pids_path);
    let mut preloaded_staged: Vec<(String, String)> = Vec::new();
    if !cfg.headless_probe {
        if cfg.keep_staged {
            match applescript::ensure_and_load_temp_playlist_tracks().await {
                Ok(rows) => {
                    log::info(&format!(
                        "[INIT] Preserved {} staged tracks in {} (--keep-staged)",
                        rows.len(),
                        applescript::TEMP_PLAYLIST_NAME
                    ));
                    preloaded_staged = rows;
                }
                Err(e) => {
                    log::error(&format!(
                        "[WARN] Could not load temporary playlist {}: {e}",
                        applescript::TEMP_PLAYLIST_NAME
                    ));
                }
            }
        } else if let Err(e) = applescript::ensure_and_clear_temp_playlist(&stale_pids).await {
            log::error(&format!(
                "[WARN] Could not prepare temporary playlist {}: {e}",
                applescript::TEMP_PLAYLIST_NAME
            ));
        } else {
            sync::save_temp_pids(&cfg.temp_pids_path, &[]);
            log::info(&format!(
                "[INIT] Ready & cleared temporary playlist {}",
                applescript::TEMP_PLAYLIST_NAME
            ));
        }
    }

    let profile_dir = cfg.profile_dir.clone();
    let headless_probe = cfg.headless_probe;
    let experimental_prefetch = cfg.experimental_prefetch;
    if !headless_probe {
        // Wait briefly for AppKit run loop so NSScreen visibleFrame reflects Dock & notch insets.
        for _ in 0..40 {
            if menubar::is_ready() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    let initial_layout = (!headless_probe).then(applescript::compute_side_by_side_layout);
    let initial_spotify_bounds = initial_layout.map(|l| cdp::WindowBounds {
        x: l.spotify_x,
        y: l.spotify_y,
        width: l.spotify_w,
        height: l.spotify_h,
    });
    let (browser_res, lib_res) = tokio::join!(
        cdp::launch_isolated_spotify_app(profile_dir, headless_probe, initial_spotify_bounds),
        LibraryIndex::load_from_music_app()
    );

    if let Some(layout) = initial_layout {
        let _ = applescript::arrange_music_windows(layout, true).await;
    }

    let library = match lib_res {
        Ok(idx) => {
            log::info(&format!("[INIT] Indexed {} Apple Music library tracks", idx.len()));
            idx
        }
        Err(e) => {
            log::error(&format!("[WARN] Could not preload Music.app library ({e})"));
            LibraryIndex::default()
        }
    };

    let catalog = CatalogResolver::new(cfg.country.clone(), cfg.cache_path.clone());
    log::info(&format!("[INIT] Loaded {} cached catalog matches", catalog.cache_len()));

    let browser = match browser_res {
        Ok(b) => b,
        Err(e) => {
            log::error(&format!("[ERR] {e}"));
            menubar::set_status(&format!("Error: {e}"), false);
            return;
        }
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (browser_tx, browser_rx) = mpsc::unbounded_channel();
    let (browser_done_tx, mut browser_done_rx) = tokio::sync::oneshot::channel();

    let verbose = cfg.verbose;
    tokio::spawn(async move {
        cdp::run_cdp_loop(
            browser,
            ev_tx,
            browser_rx,
            |s| menubar::set_status(s, true),
            verbose,
            headless_probe,
            experimental_prefetch,
        )
        .await;
        let _ = browser_done_tx.send(());
    });

    let mut engine = SyncEngine::new(cfg.clone(), library, catalog, caps);
    if !preloaded_staged.is_empty() {
        engine.hydrate_staged_tracks(preloaded_staged).await;
    }
    if !cfg.headless_probe && !cfg.experimental_prefetch && !ax::is_process_trusted() {
        log::info("[WARN] Accessibility permission needed (enable SpotApple in System Settings)");
        menubar::set_status(menubar::accessibility_needed_status(), true);
        let _ = menubar::prompt_accessibility();
        menubar::show_accessibility_guide();
        engine.mark_ax_prompted();
    }

    loop {
        tokio::select! {
            Some(ev) = ev_rx.recv() => {
                if cfg.verbose {
                    log::verbose(&format!(
                        "[EV] {:?} '{}' — '{}' pos={}ms play={} ad={} prefetch={}",
                        ev.kind, ev.title, ev.artist, ev.position_ms, ev.is_playing, ev.is_ad, ev.prefetch.len()
                    ));
                }
                engine.handle_event(ev).await;
            }
            _ = &mut browser_done_rx => {
                log::info("[EXIT] Spotify window closed; exiting SpotApple...");
                engine.save_and_cleanup_on_exit().await;
                let _ = applescript::pause().await;
                menubar::terminate_app();
                break;
            }
            Some(cmd) = ui_rx.recv() => {
                match cmd {
                    UiCommand::ToggleSync => {
                        let _ = engine.toggle_enabled().await;
                    }
                    UiCommand::ShowSpotify => {
                        let _ = browser_tx.send(BrowserCommand::BringToFront);
                    }
                    UiCommand::OpenMusic => {
                        applescript::open_music_app().await;
                    }
                    UiCommand::ArrangeWindows => {
                        let layout = applescript::compute_side_by_side_layout();
                        let _ = applescript::arrange_music_windows(layout, true).await;
                        let _ = browser_tx.send(BrowserCommand::SetBounds(cdp::WindowBounds {
                            x: layout.spotify_x,
                            y: layout.spotify_y,
                            width: layout.spotify_w,
                            height: layout.spotify_h,
                        }));
                    }
                    UiCommand::GrantAccessibility => {
                        if !ax::is_process_trusted() {
                            let _ = menubar::prompt_accessibility();
                            menubar::open_accessibility_settings();
                        }
                    }
                    UiCommand::AccessibilityGranted => {
                        log::info("[INIT] Accessibility permission granted!");
                        menubar::set_status("Connected — Accessibility ready", true);
                    }
                    UiCommand::RefreshLibrary => {
                        menubar::set_status("Refreshing Apple Music library...", true);
                        match engine.refresh_library().await {
                            Ok(count) => {
                                log::info(&format!("[INIT] Refreshed {count} Apple Music library tracks"));
                                menubar::set_status(&format!("Library refreshed ({count} tracks)"), true);
                            }
                            Err(e) => {
                                log::error(&format!("[WARN] Failed to refresh Music.app library: {e}"));
                                menubar::set_status("Library refresh failed", true);
                            }
                        }
                    }
                    UiCommand::Quit => {
                        log::info("[EXIT] Shutting down SpotApple...");
                        engine.save_and_cleanup_on_exit().await;
                        let _ = applescript::pause().await;
                        let _ = browser_tx.send(BrowserCommand::Shutdown);
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        menubar::terminate_app();
                        break;
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                log::info("[EXIT] Ctrl+C received, shutting down SpotApple...");
                engine.save_and_cleanup_on_exit().await;
                let _ = applescript::pause().await;
                let _ = browser_tx.send(BrowserCommand::Shutdown);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                menubar::terminate_app();
                break;
            }
        }
    }
}
