use crate::catalog;
use crate::config::Config;
use crate::library::{LibraryIndex, LibraryTrack};
use crate::macos::{applescript, ax, musickit};
use crate::normalize::normalize_title;
use crate::pipeline::{
    make_canonical_key, DiagnosticErrorKind, LatencySummary, PipelineCandidate, ReadySource,
    TrackLifecycleState, TrackStateMachine,
};
use crate::sync::SessionPlaylistCache;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct FocusCheckReport {
    pub music_running: bool,
    pub frontmost_before: String,
    pub frontmost_after: String,
    pub music_was_hidden_before: bool,
    pub music_is_hidden_after: bool,
    pub music_activated_count: usize,
    pub music_unhid_count: usize,
    pub ax_process_trusted: bool,
    pub background_guard_ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MusicKitProbeReport {
    pub probe_ms: f64,
    pub musickit_entitled: bool,
    pub authorization_status: String,
    pub library_read_available: bool,
    pub library_write_available: bool,
    pub system_music_player_available: bool,
    pub developer_token_configured: bool,
    pub user_token_configured: bool,
    pub musickit_search_status: String,
    pub musickit_search_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveCatalogBenchItem {
    pub label: String,
    pub ok: bool,
    pub latency_ms: f64,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkReport {
    pub synthetic_fixture_only: bool,
    pub musickit_probe: MusicKitProbeReport,
    pub library_lookup_2000_tracks: LatencySummary,
    pub session_cache_lookup: LatencySummary,
    pub state_machine_orchestration_us: f64,
    pub state_machine_dedups: u64,
    pub state_machine_cancellations: u64,
    pub state_machine_stale_pid_recoveries: u64,
    pub applescript_status_ipc: LatencySummary,
    pub applescript_verify_pid_ipc: LatencySummary,
    pub applescript_ipc_errors: usize,
    pub focus_verification: FocusCheckReport,
    pub live_catalog_probe: Vec<LiveCatalogBenchItem>,
    pub experimental_transition_ax_invocations: u64,
}

fn summarize_ms(samples: &[f64]) -> LatencySummary {
    if samples.is_empty() {
        return LatencySummary::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    LatencySummary {
        count: n,
        min_ms: sorted[0],
        p50_ms: sorted[(n - 1) * 50 / 100],
        p95_ms: sorted[(n - 1) * 95 / 100],
        max_ms: sorted[n - 1],
    }
}

fn build_synthetic_library(count: usize) -> LibraryIndex {
    let mut tracks = Vec::with_capacity(count);
    for i in 0..count {
        let name = format!("Synthetic Library Song {i:04}");
        let artist = format!("Synthetic Artist {:02}", i % 50);
        tracks.push(LibraryTrack {
            persistent_id: format!("SYNTHPID{i:08X}"),
            norm_title: normalize_title(&name),
            name,
            artist,
            duration_ms: 180_000 + ((i as u64 % 60) * 1000),
        });
    }
    LibraryIndex::from_tracks(tracks)
}

pub async fn run_benchmark_suite(cfg: &Config) -> Result<(), String> {
    // 1. Swift MusicKit & Keychain capability probe (no secrets printed)
    let probe_start = Instant::now();
    let caps = musickit::probe_capabilities()?;
    let probe_ms = probe_start.elapsed().as_secs_f64() * 1000.0;

    let mk_start = Instant::now();
    let mk_search_res = musickit::musickit_catalog_search("Synthetic Test Query", 1).await;
    let mk_search_ms = mk_start.elapsed().as_secs_f64() * 1000.0;
    let mk_search_status = match mk_search_res {
        Ok(items) => format!("ok({} items)", items.len()),
        Err(e) => format!("{e:?}"),
    };

    let musickit_probe = MusicKitProbeReport {
        probe_ms,
        musickit_entitled: caps.has_musickit_entitlement,
        authorization_status: caps.music_authorization_status,
        library_read_available: caps.music_library_read_available,
        library_write_available: caps.music_library_write_available,
        system_music_player_available: caps.system_music_player_available,
        developer_token_configured: caps.has_developer_token,
        user_token_configured: caps.has_user_token,
        musickit_search_status: mk_search_status,
        musickit_search_ms: mk_search_ms,
    };

    // 2. Synthetic 2,000-track local library lookup benchmark
    let lib = build_synthetic_library(2000);
    let mut lib_samples = Vec::with_capacity(200);
    for i in 0..200usize {
        let idx = (i * 17) % 2000;
        let title = format!("Synthetic Library Song {idx:04} (2024 Remaster)");
        let artist = format!("Synthetic Artist {:02}", idx % 50);
        let t0 = Instant::now();
        let hit = lib.find_best_match(&title, &artist, None, 180_000 + ((idx as u64 % 60) * 1000));
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(hit.is_some());
        lib_samples.push(elapsed_ms);
    }

    // 3. Synthetic SessionPlaylistCache / READY queue lookup benchmark
    let tmp_pids = std::env::temp_dir().join("spotapple_bench_pids.json");
    let mut sc = SessionPlaylistCache::default();
    for i in 0..200u64 {
        sc.insert(
            Some(&format!("synth_sp_{i}")),
            10_000_000 + i,
            &format!("Synthetic Staged Track {i:03}"),
            format!("STAGEDPID{i:07X}"),
            &tmp_pids,
        );
    }
    let mut sc_samples = Vec::with_capacity(200);
    for i in 0..200u64 {
        let t0 = Instant::now();
        let hit = sc.lookup(
            Some(&format!("synth_sp_{i}")),
            Some(10_000_000 + i),
            &format!("Synthetic Staged Track {i:03}"),
        );
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(hit.is_some());
        sc_samples.push(elapsed_ms);
    }
    let _ = std::fs::remove_file(&tmp_pids);

    // 4. Rolling state machine orchestration & invariant benchmark (100 synthetic tracks)
    let sm_start = Instant::now();
    let mut sm = TrackStateMachine::default();
    let window_a: Vec<PipelineCandidate> = (0..16usize)
        .map(|i| PipelineCandidate {
            track_id: Some(format!("synth_{i}")),
            title: format!("Synthetic Queue Track {i:02}"),
            artist: "Synthetic Ensemble".to_string(),
            album: None,
            duration_ms: 195_000,
            priority: i,
        })
        .collect();
    sm.submit_window(1, window_a.clone(), 8);
    for i in 0..4usize {
        let (k, _) = make_canonical_key(
            Some(&format!("synth_{i}")),
            &format!("Synthetic Queue Track {i:02}"),
            "Synthetic Ensemble",
        );
        sm.mark_ready(
            &k,
            ReadySource::StagedPlaylist {
                persistent_id: format!("SYNTHREADY{i:06}"),
                catalog_id: Some(5000 + i as u64),
                via_api: false,
            },
            Some(15),
        );
    }
    let task_resolving = sm.pop_next_resolve().expect("should pop unresolved item");
    // Re-submit overlapping shifted window -> drops `synth_4` (resolving) and `synth_5..8` (unknown)
    let window_b: Vec<PipelineCandidate> = (6..14usize)
        .map(|i| PipelineCandidate {
            track_id: Some(format!("synth_{i}")),
            title: format!("Synthetic Queue Track {i:02}"),
            artist: "Synthetic Ensemble".to_string(),
            album: None,
            duration_ms: 195_000,
            priority: i - 6,
        })
        .collect();
    sm.submit_window(2, window_b, 8);
    let _ = task_resolving;
    let active_k = sm.set_active_track(
        Some("synth_0"),
        "Synthetic Queue Track 00",
        "Synthetic Ensemble",
        None,
        195_000,
    );
    assert!(sm.mark_playing(&active_k));
    assert!(sm.invalidate_stale_pid(&active_k));
    sm.fail_stage(&active_k, DiagnosticErrorKind::Timeout);
    assert_eq!(sm.get_entry(&active_k).unwrap().state, TrackLifecycleState::Failed);
    let snap = sm.diagnostics_snapshot();
    let sm_us = sm_start.elapsed().as_secs_f64() * 1_000_000.0;

    // 5. Real Music.app AppleScript IPC + Focus-Preservation Verification
    let front_before = applescript::frontmost_bundle_id();
    let hidden_before = applescript::is_music_hidden();
    let mut music_activated_count = 0usize;
    let mut music_unhid_count = 0usize;

    let mut status_samples = Vec::new();
    let mut verify_samples = Vec::new();
    let mut ipc_errors = 0usize;
    let music_running = applescript::get_status().await.is_ok();

    if music_running {
        for _ in 0..15 {
            let t0 = Instant::now();
            if applescript::get_status().await.is_err() {
                ipc_errors += 1;
            }
            status_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            if applescript::is_music_frontmost() {
                music_activated_count += 1;
            }
            if hidden_before && !applescript::is_music_hidden() {
                music_unhid_count += 1;
            }
        }
        for _ in 0..15 {
            let t0 = Instant::now();
            if applescript::verify_temp_playlist_track("0000000000000000").await.is_err() {
                ipc_errors += 1;
            }
            verify_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            if applescript::is_music_frontmost() {
                music_activated_count += 1;
            }
            if hidden_before && !applescript::is_music_hidden() {
                music_unhid_count += 1;
            }
        }
    }

    let front_after = applescript::frontmost_bundle_id();
    let hidden_after = applescript::is_music_hidden();
    let focus_verification = FocusCheckReport {
        music_running,
        frontmost_before: front_before.clone(),
        frontmost_after: front_after.clone(),
        music_was_hidden_before: hidden_before,
        music_is_hidden_after: hidden_after,
        music_activated_count,
        music_unhid_count,
        ax_process_trusted: ax::is_process_trusted(),
        background_guard_ok: music_activated_count == 0
            && music_unhid_count == 0
            && front_before == front_after,
    };

    // 6. Optional live public catalog search benchmark (synthetic fixed public test tracks only)
    let mut live_catalog_probe = Vec::new();
    if cfg.benchmark_live_catalog {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .user_agent("SpotApple-Benchmark/0.6.2")
            .build()
            .map_err(|e| e.to_string())?;
        let fixtures = [
            ("fixture_01", "Blinding Lights", "The Weeknd", 200_000u64),
            ("fixture_02", "Bohemian Rhapsody", "Queen", 354_000u64),
            ("fixture_03", "Get Lucky", "Daft Punk", 369_000u64),
        ];
        for (label, title, artist, dur) in fixtures {
            let t0 = Instant::now();
            let res = catalog::resolve_remote(&client, &cfg.country, title, artist, None, dur).await;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let (ok, score) = match res {
                Ok(Some(m)) => (true, m.score),
                _ => (false, 0.0),
            };
            live_catalog_probe.push(LiveCatalogBenchItem {
                label: label.to_string(),
                ok,
                latency_ms: ms,
                score,
            });
        }
    }

    let report = BenchmarkReport {
        synthetic_fixture_only: true,
        musickit_probe,
        library_lookup_2000_tracks: summarize_ms(&lib_samples),
        session_cache_lookup: summarize_ms(&sc_samples),
        state_machine_orchestration_us: sm_us,
        state_machine_dedups: snap.dedup_hits,
        state_machine_cancellations: snap.cancellations,
        state_machine_stale_pid_recoveries: snap.stale_pid_recoveries,
        applescript_status_ipc: summarize_ms(&status_samples),
        applescript_verify_pid_ipc: summarize_ms(&verify_samples),
        applescript_ipc_errors: ipc_errors,
        focus_verification,
        live_catalog_probe,
        experimental_transition_ax_invocations: snap.ax_transition_invocations,
    };

    if cfg.benchmark_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        print_human_report(&report);
    }

    Ok(())
}

fn print_human_report(r: &BenchmarkReport) {
    println!("=== SpotApple Experimental Benchmark & Focus Verification ===");
    println!("Synthetic fixtures only: {}", r.synthetic_fixture_only);
    println!();
    println!("[1] Native Swift / MusicKit Capability Probe ({:.2} ms)", r.musickit_probe.probe_ms);
    println!("  - MusicKit entitlement present: {}", r.musickit_probe.musickit_entitled);
    println!("  - MusicAuthorization status: {}", r.musickit_probe.authorization_status);
    println!("  - MusicLibrary read available: {} | write available (macOS): {}", r.musickit_probe.library_read_available, r.musickit_probe.library_write_available);
    println!("  - SystemMusicPlayer available (macOS): {}", r.musickit_probe.system_music_player_available);
    println!("  - Keychain Developer Token: {} | User Token: {}", if r.musickit_probe.developer_token_configured { "configured" } else { "absent" }, if r.musickit_probe.user_token_configured { "configured" } else { "absent" });
    println!("  - MusicCatalogSearchRequest check: {} ({:.2} ms)", r.musickit_probe.musickit_search_status, r.musickit_probe.musickit_search_ms);
    println!();
    println!("[2] In-Memory Lookup & State Machine");
    println!(
        "  - 2,000-track LibraryIndex match (n={}): p50={:.4} ms | p95={:.4} ms | max={:.4} ms",
        r.library_lookup_2000_tracks.count,
        r.library_lookup_2000_tracks.p50_ms,
        r.library_lookup_2000_tracks.p95_ms,
        r.library_lookup_2000_tracks.max_ms
    );
    println!(
        "  - READY/SessionCache lookup (n={}): p50={:.4} ms | p95={:.4} ms | max={:.4} ms",
        r.session_cache_lookup.count,
        r.session_cache_lookup.p50_ms,
        r.session_cache_lookup.p95_ms,
        r.session_cache_lookup.max_ms
    );
    println!(
        "  - State machine cycle: {:.1} us | dedups={} | cancels={} | stale_pid_recoveries={} | transition_ax_calls={}",
        r.state_machine_orchestration_us,
        r.state_machine_dedups,
        r.state_machine_cancellations,
        r.state_machine_stale_pid_recoveries,
        r.experimental_transition_ax_invocations
    );
    println!();
    println!("[3] Live Music.app AppleScript IPC & Focus Preservation");
    println!("  - Music.app running: {}", r.focus_verification.music_running);
    if r.applescript_status_ipc.count > 0 {
        println!(
            "  - get_status IPC (n={}): min={:.2} ms | p50={:.2} ms | p95={:.2} ms | max={:.2} ms",
            r.applescript_status_ipc.count,
            r.applescript_status_ipc.min_ms,
            r.applescript_status_ipc.p50_ms,
            r.applescript_status_ipc.p95_ms,
            r.applescript_status_ipc.max_ms
        );
    }
    if r.applescript_verify_pid_ipc.count > 0 {
        println!(
            "  - verify_temp_playlist_track IPC (n={}): min={:.2} ms | p50={:.2} ms | p95={:.2} ms | max={:.2} ms",
            r.applescript_verify_pid_ipc.count,
            r.applescript_verify_pid_ipc.min_ms,
            r.applescript_verify_pid_ipc.p50_ms,
            r.applescript_verify_pid_ipc.p95_ms,
            r.applescript_verify_pid_ipc.max_ms
        );
    }
    println!(
        "  - IPC errors/timeouts: {} | Focus guard: frontmost '{}' -> '{}' | music_activated={} | music_unhid={} | pass={}",
        r.applescript_ipc_errors,
        r.focus_verification.frontmost_before,
        r.focus_verification.frontmost_after,
        r.focus_verification.music_activated_count,
        r.focus_verification.music_unhid_count,
        r.focus_verification.background_guard_ok
    );
    if !r.live_catalog_probe.is_empty() {
        println!();
        println!("[4] Synthetic Public HTTP Catalog Resolution");
        for item in &r.live_catalog_probe {
            println!(
                "  - {}: ok={} | latency={:.1} ms | score={:.2}",
                item.label, item.ok, item.latency_ms, item.score
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_synthetic_library_and_summarizes_latencies() {
        let lib = build_synthetic_library(100);
        assert_eq!(lib.len(), 100);
        let hit = lib.find_best_match("Synthetic Library Song 0042", "Synthetic Artist 42", None, 222_000);
        assert!(hit.is_some());

        let summary = summarize_ms(&[10.0, 20.0, 30.0, 40.0, 50.0]);
        assert_eq!(summary.count, 5);
        assert_eq!(summary.min_ms, 10.0);
        assert_eq!(summary.p50_ms, 30.0);
        assert_eq!(summary.max_ms, 50.0);
    }
}
