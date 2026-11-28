mod catalog;
mod cdp;
mod config;
mod library;
mod log;
mod macos;
mod normalize;
mod protocol;
mod sync;

use crate::catalog::CatalogResolver;
use crate::cdp::BrowserCommand;
use crate::config::Config;
use crate::library::LibraryIndex;
use crate::macos::menubar::UiCommand;
use crate::macos::{applescript, ax, menubar};
use crate::sync::SyncEngine;
use tokio::sync::mpsc;

fn main() {
    let cfg = match Config::from_args_and_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Configuration error: {e}");
            std::process::exit(2);
        }
    };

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
    log::info(&format!("SpotApple v0.5.1 | storefront={}", cfg.country));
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
        let _ = applescript::arrange_music_windows(layout, true, true).await;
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
        )
        .await;
        let _ = browser_done_tx.send(());
    });

    let mut engine = SyncEngine::new(cfg.clone(), library, catalog);
    if !preloaded_staged.is_empty() {
        engine.hydrate_staged_tracks(preloaded_staged).await;
    }
    if !cfg.headless_probe && !ax::is_process_trusted() {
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
                        let _ = applescript::arrange_music_windows(layout, true, true).await;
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
