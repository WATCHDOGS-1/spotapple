use crate::catalog::{self, CatalogMatch, CatalogResolver};
use crate::config::Config;
use crate::library::LibraryIndex;
use crate::log;
use crate::macos::musickit::MusicKitCapabilities;
use crate::macos::{applescript, ax, menubar};
use crate::normalize::{normalize_title, split_artists};
use crate::pipeline::{
    make_canonical_key, PipelineDiagnosticsSnapshot, ReadySource, RollingPipeline,
};
use crate::protocol::{EventKind, PrefetchTrack, SpotifyEvent};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio::task::JoinHandle;

#[derive(Debug, Default)]
pub struct SessionPlaylistCache {
    by_catalog_id: HashMap<u64, String>,
    by_sp_id: HashMap<String, String>,
    by_norm_title: HashMap<String, String>,
    added_pids: Vec<String>,
}

impl SessionPlaylistCache {
    pub fn lookup(&self, sp_track_id: Option<&str>, catalog_id: Option<u64>, title: &str) -> Option<String> {
        if let Some(cid) = catalog_id {
            if let Some(pid) = self.by_catalog_id.get(&cid) {
                return Some(pid.clone());
            }
        }
        if let Some(sid) = sp_track_id {
            if !sid.is_empty() {
                if let Some(pid) = self.by_sp_id.get(sid) {
                    return Some(pid.clone());
                }
            }
        }
        let nt = normalize_title(title);
        if !nt.is_empty() {
            if let Some(pid) = self.by_norm_title.get(&nt) {
                return Some(pid.clone());
            }
        }
        None
    }

    pub fn insert(
        &mut self,
        sp_track_id: Option<&str>,
        catalog_id: u64,
        title: &str,
        persistent_id: String,
        pids_path: &Path,
    ) {
        self.by_catalog_id.insert(catalog_id, persistent_id.clone());
        if let Some(sid) = sp_track_id {
            if !sid.is_empty() {
                self.by_sp_id.insert(sid.to_string(), persistent_id.clone());
            }
        }
        let nt = normalize_title(title);
        if !nt.is_empty() {
            self.by_norm_title.insert(nt, persistent_id.clone());
        }
        if !self.added_pids.contains(&persistent_id) {
            self.added_pids.push(persistent_id);
            save_temp_pids(pids_path, &self.added_pids);
        }
    }

    pub fn take_pids(&mut self, pids_path: &Path) -> Vec<String> {
        self.by_catalog_id.clear();
        self.by_sp_id.clear();
        self.by_norm_title.clear();
        let pids = std::mem::take(&mut self.added_pids);
        save_temp_pids(pids_path, &[]);
        pids
    }

    pub fn invalidate_pid(&mut self, bad_pid: &str, pids_path: &Path) {
        self.by_catalog_id.retain(|_, v| v != bad_pid);
        self.by_sp_id.retain(|_, v| v != bad_pid);
        self.by_norm_title.retain(|_, v| v != bad_pid);
        let prev_len = self.added_pids.len();
        self.added_pids.retain(|v| v != bad_pid);
        if self.added_pids.len() != prev_len {
            save_temp_pids(pids_path, &self.added_pids);
        }
    }
}

pub fn load_temp_pids(path: &Path) -> Vec<String> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_temp_pids(path: &Path, pids: &[String]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if pids.is_empty() {
        let _ = fs::remove_file(path);
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(pids) {
        let _ = fs::write(path, bytes);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackKey {
    track_id: String,
    norm_title: String,
    primary_artist: String,
}

impl TrackKey {
    fn from_event(ev: &SpotifyEvent) -> Self {
        let primary_artist = split_artists(&ev.artist)
            .into_iter()
            .next()
            .unwrap_or_else(|| normalize_title(&ev.artist));
        Self {
            track_id: ev.track_id.clone().unwrap_or_default(),
            norm_title: normalize_title(&ev.title),
            primary_artist,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        if !self.track_id.is_empty() && !other.track_id.is_empty() {
            return self.track_id == other.track_id;
        }
        if self.norm_title.is_empty() || self.norm_title != other.norm_title {
            return false;
        }
        self.primary_artist.is_empty()
            || other.primary_artist.is_empty()
            || self.primary_artist == other.primary_artist
            || self.primary_artist.contains(&other.primary_artist)
            || other.primary_artist.contains(&self.primary_artist)
    }
}

pub struct SyncEngine {
    config: Config,
    library: Arc<RwLock<LibraryIndex>>,
    catalog: Arc<Mutex<CatalogResolver>>,
    session_cache: Arc<Mutex<SessionPlaylistCache>>,
    music_ui_lock: Arc<Mutex<()>>,
    active_gen: Arc<AtomicU64>,
    prefetch_gen: Arc<AtomicU64>,
    stage_gen: Arc<AtomicU64>,
    live_resolving: Arc<AtomicBool>,
    prefetch_sem: Arc<Semaphore>,
    prefetched_keys: HashSet<String>,
    pipeline: Option<Arc<RollingPipeline>>,
    enabled: bool,
    prompted_ax: bool,
    current_track: Option<TrackKey>,
    last_playing: Option<bool>,
    last_seek_at: Instant,
    last_seek_target_secs: Option<f64>,
    last_track_start_at: Instant,
    last_playback_started_at: Arc<Mutex<Option<Instant>>>,
    music_active: Arc<AtomicBool>,
    inflight: Option<JoinHandle<()>>,
}

impl SyncEngine {
    pub fn new(
        config: Config,
        library: LibraryIndex,
        catalog: CatalogResolver,
        caps: MusicKitCapabilities,
    ) -> Self {
        catalog.spawn_warmup();
        let now = Instant::now();
        let library_arc = Arc::new(RwLock::new(library));
        let catalog_arc = Arc::new(Mutex::new(catalog));
        let session_arc = Arc::new(Mutex::new(SessionPlaylistCache::default()));
        let ui_lock = Arc::new(Mutex::new(()));
        let stage_gen = Arc::new(AtomicU64::new(0));
        let live_resolving = Arc::new(AtomicBool::new(false));

        let pipeline = if config.experimental_prefetch {
            let p = RollingPipeline::new(
                config.clone(),
                caps,
                Arc::clone(&library_arc),
                Arc::clone(&catalog_arc),
                Arc::clone(&session_arc),
                Arc::clone(&ui_lock),
                Arc::clone(&stage_gen),
                Arc::clone(&live_resolving),
            );
            p.spawn_workers();
            Some(p)
        } else {
            None
        };

        Self {
            config,
            library: library_arc,
            catalog: catalog_arc,
            session_cache: session_arc,
            music_ui_lock: ui_lock,
            active_gen: Arc::new(AtomicU64::new(0)),
            prefetch_gen: Arc::new(AtomicU64::new(0)),
            stage_gen,
            live_resolving,
            prefetch_sem: Arc::new(Semaphore::new(4)),
            prefetched_keys: HashSet::new(),
            pipeline,
            enabled: true,
            prompted_ax: false,
            current_track: None,
            last_playing: None,
            last_seek_at: now - Duration::from_secs(10),
            last_seek_target_secs: None,
            last_track_start_at: now - Duration::from_secs(10),
            last_playback_started_at: Arc::new(Mutex::new(None)),
            music_active: Arc::new(AtomicBool::new(false)),
            inflight: None,
        }
    }

    pub fn diagnostics_snapshot(&self) -> Option<PipelineDiagnosticsSnapshot> {
        self.pipeline
            .as_ref()
            .map(|p| p.state_machine.lock().unwrap().diagnostics_snapshot())
    }

    pub async fn refresh_library(&self) -> Result<usize, String> {
        let fresh = LibraryIndex::load_from_music_app().await?;
        let count = fresh.len();
        let mut guard = self.library.write().await;
        *guard = fresh;
        Ok(count)
    }

    pub async fn hydrate_staged_tracks(&self, tracks: Vec<(String, String)>) -> usize {
        if tracks.is_empty() {
            return 0;
        }
        let mut sc = self.session_cache.lock().await;
        let mut added = 0usize;
        for (pid, name) in tracks {
            let nt = normalize_title(&name);
            if !nt.is_empty() {
                sc.by_norm_title.insert(nt, pid.clone());
                if !sc.added_pids.contains(&pid) {
                    sc.added_pids.push(pid);
                }
                added += 1;
            }
        }
        added
    }

    pub fn mark_ax_prompted(&mut self) {
        self.prompted_ax = true;
    }

    pub async fn toggle_enabled(&mut self) -> bool {
        self.enabled = !self.enabled;
        if !self.enabled {
            self.active_gen.fetch_add(1, Ordering::AcqRel);
            self.stage_gen.fetch_add(1, Ordering::AcqRel);
            if let Some(h) = self.inflight.take() {
                h.abort();
            }
            let _ = applescript::pause().await;
            menubar::set_status("Sync paused", false);
        } else {
            self.current_track = None;
            menubar::set_status("Sync resumed — waiting for track...", true);
        }
        self.enabled
    }

    pub async fn save_and_cleanup_on_exit(&self) {
        self.prefetch_gen.fetch_add(1, Ordering::AcqRel);
        self.stage_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(snap) = self.diagnostics_snapshot() {
            pipeline_shutdown(&self.pipeline);
            log::info(&format!(
                "[EXP-METRICS] ready_hits={} lib_hits={} cold_misses={} dedups={} cancels={} stale_pid={} focus_aborts={} ax_transition={} ax_bg={}",
                snap.ready_hits,
                snap.library_hits,
                snap.cold_misses,
                snap.dedup_hits,
                snap.cancellations,
                snap.stale_pid_recoveries,
                snap.focus_steal_aborts,
                snap.ax_transition_invocations,
                snap.ax_background_invocations
            ));
        }
        {
            let mut guard = self.catalog.lock().await;
            guard.save_cache_if_dirty();
        }
        if self.config.keep_staged {
            return;
        }
        let pids = {
            let mut sc = self.session_cache.lock().await;
            sc.take_pids(&self.config.temp_pids_path)
        };
        if let Err(e) = applescript::clear_temp_playlist(&pids).await {
            log::error(&format!(
                "[WARN] Failed to clear {} on exit: {e}",
                applescript::TEMP_PLAYLIST_NAME
            ));
        }
    }

    /// Resolves visible/search tracks 2-at-a-time concurrently, then quietly pre-stages
    /// up to 6 upcoming non-library tracks into zzzSpotAppleCache behind Chrome.
    async fn start_prefetch(&mut self, tracks: Vec<PrefetchTrack>) {
        if tracks.is_empty() {
            return;
        }

        let mut pending = Vec::new();
        let mut cached_rechecks = 0usize;

        {
            let lib_guard = self.library.read().await;
            let sc_guard = self.session_cache.lock().await;
            for t in tracks {
                if t.title.trim().is_empty() {
                    continue;
                }
                if lib_guard
                    .find_best_match(&t.title, &t.artist, t.album.as_deref(), t.duration_ms)
                    .is_some()
                {
                    continue;
                }
                if sc_guard
                    .lookup(t.track_id.as_deref(), None, &t.title)
                    .is_some()
                {
                    continue;
                }
                let key = t
                    .track_id
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        format!("{}|{}", normalize_title(&t.title), normalize_title(&t.artist))
                    });
                if self.prefetched_keys.insert(key) {
                    pending.push(t);
                } else if cached_rechecks < 15 {
                    // Already cached URL from an earlier scroll/search — still eligible for zzz pre-staging
                    cached_rechecks += 1;
                    pending.push(t);
                }
                if pending.len() >= 15 {
                    break;
                }
            }
        }
        if self.prefetched_keys.len() > 3000 {
            self.prefetched_keys.clear();
        }

        if pending.is_empty() {
            return;
        }

        let my_pgen = self.prefetch_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let my_sgen = self.stage_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let pgen_ref = Arc::clone(&self.prefetch_gen);
        let sgen_ref = Arc::clone(&self.stage_gen);
        let catalog = Arc::clone(&self.catalog);
        let session_cache = Arc::clone(&self.session_cache);
        let music_ui_lock = Arc::clone(&self.music_ui_lock);
        let live_resolving = Arc::clone(&self.live_resolving);
        let sem = Arc::clone(&self.prefetch_sem);
        let temp_pids_path = self.config.temp_pids_path.clone();

        tokio::spawn(async move {
            let (client, country) = {
                let guard = catalog.lock().await;
                (guard.client(), guard.country().to_string())
            };

            let mut handles = Vec::with_capacity(pending.len());
            for (idx, item) in pending.into_iter().enumerate() {
                if pgen_ref.load(Ordering::Acquire) != my_pgen {
                    break;
                }
                let catalog_item = Arc::clone(&catalog);
                let client_item = client.clone();
                let country_item = country.clone();
                let sem_item = Arc::clone(&sem);
                let pgen_item = Arc::clone(&pgen_ref);
                let live_item = Arc::clone(&live_resolving);

                handles.push(tokio::spawn(async move {
                    let Ok(_permit) = sem_item.acquire_owned().await else {
                        return None;
                    };
                    while live_item.load(Ordering::Acquire) {
                        if pgen_item.load(Ordering::Acquire) != my_pgen {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    if pgen_item.load(Ordering::Acquire) != my_pgen {
                        return None;
                    }
                    let cached = {
                        let guard = catalog_item.lock().await;
                        guard.get_cached(item.track_id.as_deref(), &item.title, &item.artist)
                    };
                    if let Some(hit) = cached {
                        return Some((idx, item.track_id, hit, false));
                    }
                    if let Ok(Some(found)) = catalog::resolve_remote(
                        &client_item,
                        &country_item,
                        &item.title,
                        &item.artist,
                        item.album.as_deref(),
                        item.duration_ms,
                    )
                    .await
                    {
                        let mut guard = catalog_item.lock().await;
                        guard.put_cached(
                            item.track_id.as_deref(),
                            &item.title,
                            &item.artist,
                            found.clone(),
                        );
                        return Some((idx, item.track_id, found, true));
                    }
                    None
                }));
            }

            let mut resolved_newly = 0usize;
            let mut to_stage: Vec<(usize, Option<String>, CatalogMatch)> = Vec::new();
            for h in handles {
                if let Ok(Some((idx, sp_id, cat_match, was_new))) = h.await {
                    if was_new {
                        resolved_newly += 1;
                    }
                    to_stage.push((idx, sp_id, cat_match));
                }
            }
            if resolved_newly > 0 {
                let mut guard = catalog.lock().await;
                guard.save_cache_if_dirty();
                log::info(&format!(
                    "[PREFETCH] Pre-cached {resolved_newly} upcoming/search Spotify tracks"
                ));
            }

            if !ax::is_process_trusted() || sgen_ref.load(Ordering::Acquire) != my_sgen {
                return;
            }

            to_stage.sort_by_key(|(idx, _, _)| *idx);
            let mut staged_count = 0usize;
            for (_, sp_id, cat_match) in to_stage.into_iter().take(6) {
                if sgen_ref.load(Ordering::Acquire) != my_sgen {
                    break;
                }
                if live_resolving.load(Ordering::Acquire) || applescript::is_music_frontmost() {
                    break;
                }
                let already_staged = {
                    let guard = session_cache.lock().await;
                    guard
                        .lookup(sp_id.as_deref(), Some(cat_match.track_id), &cat_match.track_name)
                        .is_some()
                };
                if already_staged {
                    continue;
                }

                let ok = stage_one_track(
                    sp_id.as_deref(),
                    &cat_match,
                    &session_cache,
                    &music_ui_lock,
                    &temp_pids_path,
                    &sgen_ref,
                    my_sgen,
                )
                .await;
                if ok {
                    staged_count += 1;
                } else if sgen_ref.load(Ordering::Acquire) != my_sgen {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            if staged_count > 0 {
                log::info(&format!(
                    "[PRE-STAGE] Added {staged_count} playlist/search tracks to {} for instant playback",
                    applescript::TEMP_PLAYLIST_NAME
                ));
            }
        });
    }

    pub async fn handle_event(&mut self, ev: SpotifyEvent) {
        if !self.enabled {
            return;
        }

        if ev.kind == EventKind::Prefetch {
            if let Some(ref pipeline) = self.pipeline {
                pipeline
                    .submit_prefetch_batch(ev.queue_epoch, ev.prefetch)
                    .await;
            } else {
                self.start_prefetch(ev.prefetch).await;
            }
            return;
        }

        let now = Instant::now();

        if ev.is_ad || ev.title.trim().is_empty() {
            if self.last_playing == Some(true) {
                self.last_playing = Some(false);
                self.active_gen.fetch_add(1, Ordering::AcqRel);
                if let Some(h) = self.inflight.take() {
                    h.abort();
                }
                let _ = applescript::pause().await;
                menubar::set_status("Spotify ad — Apple Music paused", true);
                log::info("[SYNC] Spotify ad/empty -> paused Music.app");
            }
            return;
        }

        let new_key = TrackKey::from_event(&ev);
        let is_new_track = self
            .current_track
            .as_ref()
            .map_or(true, |cur| !cur.matches(&new_key));

        if is_new_track {
            let is_initial_sync = self.current_track.is_none();
            self.current_track = Some(new_key);
            self.last_playing = Some(ev.is_playing);
            self.last_seek_at = now;
            self.last_seek_target_secs = None;
            self.last_track_start_at = now;

            let had_inflight = self.inflight.as_ref().map_or(false, |h| !h.is_finished());
            if let Some(h) = self.inflight.take() {
                h.abort();
            }
            let my_gen = self.active_gen.fetch_add(1, Ordering::AcqRel) + 1;
            // Preempt background pre-staging immediately on track switch so music_ui_lock frees fast.
            self.stage_gen.fetch_add(1, Ordering::AcqRel);
            *self.last_playback_started_at.lock().await = None;

            let need_ax_prompt = if !self.config.headless_probe
                && !self.config.experimental_prefetch
                && !self.prompted_ax
                && !ax::is_process_trusted()
            {
                let lib_guard = self.library.read().await;
                lib_guard
                    .find_best_match(&ev.title, &ev.artist, ev.album.as_deref(), ev.duration_ms)
                    .is_none()
            } else {
                false
            };
            if need_ax_prompt {
                self.prompted_ax = true;
                menubar::show_accessibility_guide();
            }

            let library = Arc::clone(&self.library);
            let catalog = Arc::clone(&self.catalog);
            let session_cache = Arc::clone(&self.session_cache);
            let music_ui_lock = Arc::clone(&self.music_ui_lock);
            let active_gen = Arc::clone(&self.active_gen);
            let stage_gen = Arc::clone(&self.stage_gen);
            let live_resolving = Arc::clone(&self.live_resolving);
            let last_playback_started_at = Arc::clone(&self.last_playback_started_at);
            let music_active = Arc::clone(&self.music_active);
            let temp_pids_path = self.config.temp_pids_path.clone();
            let pipeline_opt = self.pipeline.clone();

            let label = if ev.artist.is_empty() {
                format!("Syncing: {}", ev.title)
            } else {
                format!("Syncing: {} — {}", ev.title, ev.artist)
            };
            menubar::set_status(&label, true);

            self.inflight = Some(tokio::spawn(async move {
                if had_inflight {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                if active_gen.load(Ordering::Acquire) != my_gen {
                    return;
                }
                if let Some(pipeline) = pipeline_opt {
                    sync_new_track_experimental(
                        ev,
                        now,
                        is_initial_sync,
                        library,
                        session_cache,
                        pipeline,
                        temp_pids_path,
                        active_gen,
                        last_playback_started_at,
                        music_active,
                        my_gen,
                    )
                    .await;
                } else {
                    sync_new_track(
                        ev,
                        now,
                        is_initial_sync,
                        library,
                        catalog,
                        session_cache,
                        music_ui_lock,
                        temp_pids_path,
                        active_gen,
                        stage_gen,
                        live_resolving,
                        last_playback_started_at,
                        music_active,
                        my_gen,
                    )
                    .await;
                }
            }));
            return;
        }

        if let Some(ref mut cur) = self.current_track {
            if cur.track_id.is_empty() && !new_key.track_id.is_empty() {
                cur.track_id = new_key.track_id;
            }
        }

        if self.last_playing != Some(ev.is_playing) {
            self.last_playing = Some(ev.is_playing);

            if self.inflight.as_ref().map_or(false, |h| !h.is_finished()) {
                return;
            }

            if ev.is_playing {
                if applescript::resume_and_seek(None).await.is_ok() {
                    menubar::set_status(&format!("Playing: {} — {}", ev.title, ev.artist), true);
                    log::info("[SYNC] Resumed Music.app");
                }
            } else {
                let _ = applescript::pause().await;
                menubar::set_status(&format!("Paused: {} — {}", ev.title, ev.artist), true);
                log::info("[SYNC] Paused Music.app");
            }
            return;
        }

        if !ev.is_playing || self.inflight.as_ref().map_or(false, |h| !h.is_finished()) {
            return;
        }

        let started_grace_ok = {
            let guard = self.last_playback_started_at.lock().await;
            guard.map_or(false, |t| now.duration_since(t) >= Duration::from_secs(6))
        };
        let past_start_grace =
            now.duration_since(self.last_track_start_at) >= Duration::from_secs(6)
                && started_grace_ok;
        let cooldown_ok = now.duration_since(self.last_seek_at) >= Duration::from_millis(1200);

        if ev.kind == EventKind::Seek && past_start_grace && cooldown_ok {
            let target_secs = ev.position_ms as f64 / 1000.0;
            if let Some(prev_target) = self.last_seek_target_secs {
                if (prev_target - target_secs).abs() < 2.5
                    && now.duration_since(self.last_seek_at) < Duration::from_secs(3)
                {
                    return;
                }
            }
            if let Ok(status) = applescript::get_status().await {
                if titles_loosely_match(&status.track_name, &ev.title)
                    && (status.position_secs - target_secs).abs() > self.config.drift_tolerance_secs
                {
                    if applescript::set_position(target_secs).await.is_ok() {
                        self.last_seek_at = now;
                        self.last_seek_target_secs = Some(target_secs);
                        log::info(&format!("[SYNC] User seeked -> {:.1}s", target_secs));
                    }
                }
            }
        }
    }
}

async fn stage_one_track(
    sp_track_id: Option<&str>,
    cat_match: &CatalogMatch,
    session_cache: &Arc<Mutex<SessionPlaylistCache>>,
    music_ui_lock: &Arc<Mutex<()>>,
    temp_pids_path: &Path,
    stage_gen: &Arc<AtomicU64>,
    my_sgen: u64,
) -> bool {
    let _ui_guard = music_ui_lock.lock().await;
    if stage_gen.load(Ordering::Acquire) != my_sgen || applescript::is_music_frontmost() {
        return false;
    }

    if let Ok(Some((pid, _))) = applescript::find_temp_playlist_match(
        &cat_match.track_name,
        &cat_match.artist_name,
        cat_match.duration_ms,
    )
    .await
    {
        let mut sc = session_cache.lock().await;
        sc.insert(
            sp_track_id,
            cat_match.track_id,
            &cat_match.track_name,
            pid,
            temp_pids_path,
        );
        return true;
    }

    if applescript::open_catalog_url(&cat_match.music_url).await.is_err() {
        return false;
    }

    let title_for_ax = cat_match.track_name.clone();
    let artist_for_ax = cat_match.artist_name.clone();
    let duration_for_ax = cat_match.duration_ms;
    let gen_for_ax = Arc::clone(stage_gen);
    let ax_res = tokio::task::spawn_blocking(move || {
        ax::stage_catalog_track_blocking(
            &title_for_ax,
            &artist_for_ax,
            duration_for_ax,
            &gen_for_ax,
            my_sgen,
        )
    })
    .await;

    if !matches!(ax_res, Ok(Ok(ax::CatalogPlayTrigger::AddedToTempPlaylist))) {
        return false;
    }

    for step in 0..30 {
        if stage_gen.load(Ordering::Acquire) != my_sgen {
            return false;
        }
        if let Ok(Some((pid, _name))) = applescript::find_temp_playlist_match(
            &cat_match.track_name,
            &cat_match.artist_name,
            cat_match.duration_ms,
        )
        .await
        {
            let mut sc = session_cache.lock().await;
            sc.insert(
                sp_track_id,
                cat_match.track_id,
                &cat_match.track_name,
                pid,
                temp_pids_path,
            );
            return true;
        }
        let wait_ms = if step < 8 { 15 } else { 40 };
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }
    false
}

async fn finish_playback_state(
    ev: &SpotifyEvent,
    label_title: &str,
    label_artist: &str,
    last_playback_started_at: &Arc<Mutex<Option<Instant>>>,
    music_active: &Arc<AtomicBool>,
) {
    music_active.store(true, Ordering::Release);
    *last_playback_started_at.lock().await = Some(Instant::now());
    if !ev.is_playing {
        let _ = applescript::pause().await;
        menubar::set_status(&format!("Paused: {label_title} — {label_artist}"), true);
    } else {
        menubar::set_status(&format!("Playing: {label_title} — {label_artist}"), true);
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_new_track(
    ev: SpotifyEvent,
    event_received_at: Instant,
    is_initial_sync: bool,
    library: Arc<RwLock<LibraryIndex>>,
    catalog: Arc<Mutex<CatalogResolver>>,
    session_cache: Arc<Mutex<SessionPlaylistCache>>,
    music_ui_lock: Arc<Mutex<()>>,
    temp_pids_path: PathBuf,
    active_gen: Arc<AtomicU64>,
    stage_gen: Arc<AtomicU64>,
    live_resolving: Arc<AtomicBool>,
    last_playback_started_at: Arc<Mutex<Option<Instant>>>,
    music_active: Arc<AtomicBool>,
    my_gen: u64,
) {
    let mut music_already_active = music_active.load(Ordering::Acquire);
    if is_initial_sync {
        if let Ok(status) = applescript::get_status().await {
            music_already_active = status.state != applescript::PlayerState::Stopped;
            music_active.store(music_already_active, Ordering::Release);
            if status.state == applescript::PlayerState::Playing
                && titles_loosely_match(&status.track_name, &ev.title)
            {
                *last_playback_started_at.lock().await = Some(Instant::now());
                menubar::set_status(&format!("Playing: {} — {}", ev.title, ev.artist), true);
                log::verbose(&format!(
                    "[SYNC] Already playing '{}' in Music.app (skipping restart)",
                    status.track_name
                ));
                return;
            }
        }
    }

    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    // 1. Personal Apple Music library match (~20-35ms, zero UI)
    let lib_hit = {
        let lib_guard = library.read().await;
        lib_guard
            .find_best_match(&ev.title, &ev.artist, ev.album.as_deref(), ev.duration_ms)
            .map(|(t, score)| (t.clone(), score))
    };
    if let Some((lib_track, score)) = lib_hit {
        match applescript::play_library_track(&lib_track.persistent_id).await {
            Ok(()) => {
                finish_playback_state(
                    &ev,
                    &lib_track.name,
                    &lib_track.artist,
                    &last_playback_started_at,
                    &music_active,
                )
                .await;
                let total_ms = event_received_at.elapsed().as_millis();
                log::info(&format!(
                    "[SYNC] {} — {} (library match {:.0}%, {}ms)",
                    lib_track.name,
                    lib_track.artist,
                    score * 100.0,
                    total_ms
                ));
                return;
            }
            Err(e) => {
                log::error(&format!(
                    "[WARN] Library playback failed, falling back to catalog: {e}"
                ));
            }
        }
    }

    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    // 2. Fast in-session zzzSpotAppleCache hit BEFORE even waiting on catalog HTTP (if track_id or title was staged)
    let early_staged_pid = {
        let guard = session_cache.lock().await;
        guard.lookup(ev.track_id.as_deref(), None, &ev.title)
    };
    if let Some(pid) = early_staged_pid {
        if applescript::play_temp_playlist_track(&pid).await.is_ok() {
            finish_playback_state(
                &ev,
                &ev.title,
                &ev.artist,
                &last_playback_started_at,
                &music_active,
            )
            .await;
            let total_ms = event_received_at.elapsed().as_millis();
            log::info(&format!(
                "[SYNC] {} — {} (zzzSpotAppleCache instant hit, {}ms)",
                ev.title, ev.artist, total_ms
            ));
            return;
        }
    }

    // Preempt any active background pre-staging immediately for live non-library clicks.
    stage_gen.fetch_add(1, Ordering::AcqRel);

    // 3. Fast cache check + priority lock-free remote lookup against Apple Music / iTunes
    let cached = {
        let guard = catalog.lock().await;
        guard.get_cached(ev.track_id.as_deref(), &ev.title, &ev.artist)
    };

    let cat_match: CatalogMatch = if let Some(hit) = cached {
        hit
    } else {
        let lookup_start = Instant::now();
        stage_gen.fetch_add(1, Ordering::AcqRel);
        live_resolving.store(true, Ordering::Release);
        let (client, country) = {
            let guard = catalog.lock().await;
            (guard.client(), guard.country().to_string())
        };
        let resolved = catalog::resolve_remote(
            &client,
            &country,
            &ev.title,
            &ev.artist,
            ev.album.as_deref(),
            ev.duration_ms,
        )
        .await;
        live_resolving.store(false, Ordering::Release);

        match resolved {
            Ok(Some(m)) => {
                log::verbose(&format!(
                    "[SEARCH] Resolved '{}' -> '{}' in {}ms",
                    ev.title,
                    m.track_name,
                    lookup_start.elapsed().as_millis()
                ));
                {
                    let mut guard = catalog.lock().await;
                    guard.put_cached(ev.track_id.as_deref(), &ev.title, &ev.artist, m.clone());
                }
                let catalog_bg = Arc::clone(&catalog);
                tokio::spawn(async move {
                    let mut guard = catalog_bg.lock().await;
                    guard.save_cache_if_dirty();
                });
                m
            }
            Ok(None) | Err(_) => {
                if let Err(ref e) = resolved {
                    log::error(&format!("[ERR] Catalog lookup failed: {e}"));
                } else {
                    log::info(&format!(
                        "[MISS] No remote Apple Music match for '{}' — '{}'; trying background Music.app search",
                        ev.title, ev.artist
                    ));
                }
                if ax::is_process_trusted() && !applescript::is_music_frontmost() {
                    stage_gen.fetch_add(1, Ordering::AcqRel);
                    let _ui_guard = music_ui_lock.lock().await;
                    if try_in_app_background_search(
                        &ev,
                        &ev.title,
                        &ev.artist,
                        None,
                        &active_gen,
                        &last_playback_started_at,
                        &music_active,
                        my_gen,
                        event_received_at,
                    )
                    .await
                    {
                        return;
                    }
                }
                menubar::set_status(&format!("Not found on Apple Music: {}", ev.title), true);
                return;
            }
        }
    };

    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    // 4. Re-check zzzSpotAppleCache by resolved Apple catalog ID (~8-32ms instant playback)
    let cached_pid = {
        let guard = session_cache.lock().await;
        guard.lookup(
            ev.track_id.as_deref(),
            Some(cat_match.track_id),
            &cat_match.track_name,
        )
    };
    if let Some(pid) = cached_pid {
        if applescript::play_temp_playlist_track(&pid).await.is_ok() {
            finish_playback_state(
                &ev,
                &cat_match.track_name,
                &cat_match.artist_name,
                &last_playback_started_at,
                &music_active,
            )
            .await;
            let total_ms = event_received_at.elapsed().as_millis();
            log::info(&format!(
                "[SYNC] {} — {} (zzzSpotAppleCache hit, {}ms)",
                cat_match.track_name, cat_match.artist_name, total_ms
            ));
            return;
        }
    }

    // Do NOT jump Music.app silently to an album page if Accessibility is not granted yet.
    if !ax::is_process_trusted() {
        menubar::set_status(menubar::accessibility_needed_status(), true);
        log::error(&format!(
            "[ERR] Accessibility not granted yet — skipped opening album for '{}'",
            cat_match.track_name
        ));
        return;
    }

    // Preempt any background Music.app staging immediately before acquiring UI lock.
    stage_gen.fetch_add(1, Ordering::AcqRel);
    let _ui_guard = music_ui_lock.lock().await;
    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    log::verbose(&format!(
        "[CAT] Opening {} — {} (score {:.0}%): {}",
        cat_match.track_name,
        cat_match.artist_name,
        cat_match.score * 100.0,
        cat_match.music_url
    ));

    if let Err(e) = applescript::open_catalog_url(&cat_match.music_url).await {
        log::error(&format!("[ERR] Failed to open catalog URL in Music.app: {e}"));
        return;
    }

    let title_for_ax = cat_match.track_name.clone();
    let artist_for_ax = cat_match.artist_name.clone();
    let duration_for_ax = ev.duration_ms.max(cat_match.duration_ms);
    let gen_for_ax = Arc::clone(&active_gen);
    let ax_res = tokio::task::spawn_blocking(move || {
        ax::trigger_catalog_play_blocking(
            &title_for_ax,
            &artist_for_ax,
            duration_for_ax,
            music_already_active,
            &gen_for_ax,
            my_gen,
        )
    })
    .await;

    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    match ax_res {
        Ok(Ok(ax::CatalogPlayTrigger::StartedDirect)) => {}
        Ok(Ok(ax::CatalogPlayTrigger::AddedToTempPlaylist)) => {
            let mut started_pid: Option<String> = None;
            for step in 0..30 {
                if active_gen.load(Ordering::Acquire) != my_gen {
                    return;
                }
                match applescript::find_and_play_temp_playlist_recent(&cat_match.track_name).await {
                    Ok(Some((pid, _name))) => {
                        started_pid = Some(pid);
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::error(&format!("[WARN] zzzSpotAppleCache play poll failed: {e}"));
                    }
                }
                let wait_ms = if step < 8 { 15 } else { 40 };
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            if let Some(pid) = started_pid {
                let mut sc = session_cache.lock().await;
                sc.insert(
                    ev.track_id.as_deref(),
                    cat_match.track_id,
                    &cat_match.track_name,
                    pid,
                    &temp_pids_path,
                );
            } else {
                log::error(&format!(
                    "[ERR] Added '{}' to {} but could not start track",
                    cat_match.track_name,
                    applescript::TEMP_PLAYLIST_NAME
                ));
                menubar::set_status(&format!("Play timed out: {}", cat_match.track_name), true);
                return;
            }
        }
        Ok(Ok(ax::CatalogPlayTrigger::QueuedPlayNext)) => {
            if let Err(e) = applescript::advance_next_and_play().await {
                log::error(&format!("[ERR] advance_next_and_play failed: {e}"));
                return;
            }
        }
        Ok(Err(ax::AxPlayError::Cancelled))
        | Ok(Err(ax::AxPlayError::DeferredBusy))
        | Ok(Err(ax::AxPlayError::FocusStolen)) => return,
        Ok(Err(ax::AxPlayError::NotTrusted)) => {
            menubar::set_status(menubar::accessibility_needed_status(), true);
            log::error("[ERR] Accessibility permission not granted for SpotApple");
            return;
        }
        Ok(Err(ax::AxPlayError::Other(e))) => {
            if !applescript::is_music_frontmost()
                && try_in_app_background_search(
                    &ev,
                    &cat_match.track_name,
                    &cat_match.artist_name,
                    Some(cat_match.track_id),
                    &active_gen,
                    &last_playback_started_at,
                    &music_active,
                    my_gen,
                    event_received_at,
                )
                .await
            {
                return;
            }
            menubar::set_status(&format!("Play failed: {}", cat_match.track_name), true);
            log::error(&format!("[ERR] Music.app AX play trigger failed: {e}"));
            return;
        }
        Err(e) => {
            log::error(&format!("[ERR] AX task panicked: {e}"));
            return;
        }
    }

    finish_playback_state(
        &ev,
        &cat_match.track_name,
        &cat_match.artist_name,
        &last_playback_started_at,
        &music_active,
    )
    .await;
    let total_ms = event_received_at.elapsed().as_millis();
    log::info(&format!(
        "[SYNC] {} — {} (catalog {:.0}%, {}ms)",
        cat_match.track_name,
        cat_match.artist_name,
        cat_match.score * 100.0,
        total_ms
    ));
}

#[allow(clippy::too_many_arguments)]
async fn try_in_app_background_search(
    ev: &SpotifyEvent,
    target_title: &str,
    target_artist: &str,
    catalog_id: Option<u64>,
    active_gen: &Arc<AtomicU64>,
    last_playback_started_at: &Arc<Mutex<Option<Instant>>>,
    music_active: &Arc<AtomicBool>,
    my_gen: u64,
    event_received_at: Instant,
) -> bool {
    if active_gen.load(Ordering::Acquire) != my_gen {
        return false;
    }
    let primary_artist = split_artists(target_artist)
        .into_iter()
        .next()
        .unwrap_or_default();
    let query = if primary_artist.is_empty() {
        normalize_title(target_title)
    } else {
        format!("{} {primary_artist}", normalize_title(target_title))
    };
    let t_title = target_title.to_string();
    let t_artist = target_artist.to_string();
    let gen_ref = Arc::clone(active_gen);
    let ax_search_res = tokio::task::spawn_blocking(move || {
        ax::search_catalog_lockup_play_blocking(
            &query,
            &t_title,
            &t_artist,
            catalog_id,
            &gen_ref,
            my_gen,
        )
    })
    .await;
    if matches!(ax_search_res, Ok(Ok(_))) {
        finish_playback_state(
            ev,
            target_title,
            target_artist,
            last_playback_started_at,
            music_active,
        )
        .await;
        let total_ms = event_received_at.elapsed().as_millis();
        log::info(&format!(
            "[SYNC] {} — {} (in-app background search, {}ms)",
            target_title, target_artist, total_ms
        ));
        return true;
    }
    false
}

fn pipeline_shutdown(pipeline: &Option<Arc<RollingPipeline>>) {
    if let Some(ref p) = pipeline {
        p.shutdown();
    }
}

fn titles_loosely_match(a: &str, b: &str) -> bool {
    let na = normalize_title(a);
    let nb = normalize_title(b);
    !na.is_empty() && !nb.is_empty() && (na == nb || na.contains(&nb) || nb.contains(&na))
}

/// Experimental zero-AX, zero-discovery playback transition controller.
/// Playback transitions only dispatch against LocalLibrary or pre-staged READY persistent IDs.
#[allow(clippy::too_many_arguments)]
async fn sync_new_track_experimental(
    ev: SpotifyEvent,
    event_received_at: Instant,
    is_initial_sync: bool,
    library: Arc<RwLock<LibraryIndex>>,
    session_cache: Arc<Mutex<SessionPlaylistCache>>,
    pipeline: Arc<RollingPipeline>,
    temp_pids_path: PathBuf,
    active_gen: Arc<AtomicU64>,
    last_playback_started_at: Arc<Mutex<Option<Instant>>>,
    music_active: Arc<AtomicBool>,
    my_gen: u64,
) {
    if is_initial_sync {
        if let Ok(status) = applescript::get_status().await {
            music_active.store(
                status.state != applescript::PlayerState::Stopped,
                Ordering::Release,
            );
            if status.state == applescript::PlayerState::Playing
                && titles_loosely_match(&status.track_name, &ev.title)
            {
                *last_playback_started_at.lock().await = Some(Instant::now());
                menubar::set_status(&format!("Playing: {} — {}", ev.title, ev.artist), true);
                return;
            }
        }
    }

    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    let (canon_key, _) = make_canonical_key(ev.track_id.as_deref(), &ev.title, &ev.artist);

    // 1. Local Apple Music library match (zero UI, zero discovery)
    let lib_hit = {
        let lib_guard = library.read().await;
        lib_guard
            .find_best_match(&ev.title, &ev.artist, ev.album.as_deref(), ev.duration_ms)
            .map(|(t, score)| (t.clone(), score))
    };
    if let Some((lib_track, score)) = lib_hit {
        match applescript::play_library_track(&lib_track.persistent_id).await {
            Ok(()) => {
                finish_playback_state(
                    &ev,
                    &lib_track.name,
                    &lib_track.artist,
                    &last_playback_started_at,
                    &music_active,
                )
                .await;
                let total_ms = event_received_at.elapsed().as_millis() as f64;
                {
                    let mut sm = pipeline.state_machine.lock().unwrap();
                    let active_key = sm.set_active_track(
                        ev.track_id.as_deref(),
                        &ev.title,
                        &ev.artist,
                        ev.album.as_deref(),
                        ev.duration_ms,
                    );
                    sm.metrics.library_hits += 1;
                    sm.metrics.record_transition_ms(total_ms);
                    sm.mark_ready(
                        &active_key,
                        ReadySource::LocalLibrary {
                            persistent_id: lib_track.persistent_id,
                        },
                        Some(0),
                    );
                    sm.mark_playing(&active_key);
                }
                log::info(&format!(
                    "[EXP-SYNC] {} — {} (library {:.0}%, {:.0}ms)",
                    lib_track.name,
                    lib_track.artist,
                    score * 100.0,
                    total_ms
                ));
                pipeline.on_playback_started();
                return;
            }
            Err(e) => {
                log::error(&format!(
                    "[WARN] Library playback failed, invalidating stale PID: {e}"
                ));
                let mut sm = pipeline.state_machine.lock().unwrap();
                sm.invalidate_stale_pid(&canon_key);
            }
        }
    }

    if active_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    // 2. READY queue / SessionPlaylistCache lookup (zero AX, zero catalog search)
    let ready_lookup = pipeline.lookup_ready_by_metadata(
        ev.track_id.as_deref(),
        &ev.title,
        &ev.artist,
    );
    let session_pid = if let Some((_, ref src)) = ready_lookup {
        Some(src.persistent_id().to_string())
    } else {
        let sc = session_cache.lock().await;
        sc.lookup(ev.track_id.as_deref(), None, &ev.title)
    };

    if let Some(pid) = session_pid {
        match applescript::play_temp_playlist_track(&pid).await {
            Ok(()) => {
                finish_playback_state(
                    &ev,
                    &ev.title,
                    &ev.artist,
                    &last_playback_started_at,
                    &music_active,
                )
                .await;
                let total_ms = event_received_at.elapsed().as_millis() as f64;
                {
                    let mut sm = pipeline.state_machine.lock().unwrap();
                    let active_key = sm.set_active_track(
                        ev.track_id.as_deref(),
                        &ev.title,
                        &ev.artist,
                        ev.album.as_deref(),
                        ev.duration_ms,
                    );
                    sm.metrics.ready_hits += 1;
                    sm.metrics.record_transition_ms(total_ms);
                    sm.mark_ready(
                        &active_key,
                        ReadySource::StagedPlaylist {
                            persistent_id: pid,
                            catalog_id: None,
                            via_api: false,
                        },
                        Some(0),
                    );
                    sm.mark_playing(&active_key);
                }
                log::info(&format!(
                    "[EXP-SYNC] {} — {} (READY hit, {:.0}ms)",
                    ev.title, ev.artist, total_ms
                ));
                pipeline.on_playback_started();
                return;
            }
            Err(e) => {
                log::error(&format!(
                    "[WARN] Staged PID stale/unplayable, recovering in background: {e}"
                ));
                {
                    let mut sc = session_cache.lock().await;
                    sc.invalidate_pid(&pid, &temp_pids_path);
                }
                let mut sm = pipeline.state_machine.lock().unwrap();
                sm.invalidate_stale_pid(&canon_key);
            }
        }
    }

    // 3. Cold miss: NEVER invoke AX or open_catalog_url during playback transition.
    // Pause previous Music.app playback cleanly, promote track to priority 0 in background pipeline,
    // and dispatch playback once background staging reaches READY.
    let _ = applescript::pause().await;
    {
        let mut sm = pipeline.state_machine.lock().unwrap();
        sm.metrics.cold_misses += 1;
    }
    menubar::set_status(&format!("Preparing: {} — {}", ev.title, ev.artist), true);

    let key = pipeline.promote_active_track(
        ev.track_id.as_deref(),
        &ev.title,
        &ev.artist,
        ev.album.as_deref(),
        ev.duration_ms,
    );

    if let Some(src) = pipeline
        .wait_until_ready_or_terminal(&key, &active_gen, my_gen, Duration::from_secs(12))
        .await
    {
        if active_gen.load(Ordering::Acquire) != my_gen {
            return;
        }
        let play_res = match src {
            ReadySource::LocalLibrary { ref persistent_id } => {
                applescript::play_library_track(persistent_id).await
            }
            ReadySource::StagedPlaylist {
                ref persistent_id, ..
            } => applescript::play_temp_playlist_track(persistent_id).await,
        };
        if play_res.is_ok() {
            // Start cleanly at 0s without rubberbanding to match small Spotify lead offsets.
            finish_playback_state(
                &ev,
                &ev.title,
                &ev.artist,
                &last_playback_started_at,
                &music_active,
            )
            .await;
            let total_ms = event_received_at.elapsed().as_millis() as f64;
            {
                let mut sm = pipeline.state_machine.lock().unwrap();
                sm.metrics.record_transition_ms(total_ms);
                sm.mark_playing(&key);
            }
            log::info(&format!(
                "[EXP-SYNC] {} — {} (deferred background READY, {:.0}ms)",
                ev.title, ev.artist, total_ms
            ));
            pipeline.on_playback_started();
            return;
        }
    }

    if active_gen.load(Ordering::Acquire) == my_gen {
        if ax::is_process_trusted()
            && !applescript::is_music_frontmost()
            && try_in_app_background_search(
                &ev,
                &ev.title,
                &ev.artist,
                None,
                &active_gen,
                &last_playback_started_at,
                &music_active,
                my_gen,
                event_received_at,
            )
            .await
        {
            pipeline.on_playback_started();
            return;
        }
        menubar::set_status(&format!("Waiting for prep: {}", ev.title), true);
        log::info(&format!(
            "[EXP-MISS] Track not READY before transition: '{}'",
            ev.title
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::musickit::MusicKitCapabilities;

    fn dummy_caps() -> MusicKitCapabilities {
        MusicKitCapabilities {
            status: "ok".to_string(),
            has_musickit_entitlement: false,
            music_authorization_status: "authorized".to_string(),
            music_library_read_available: true,
            music_library_write_available: false,
            system_music_player_available: false,
            has_developer_token: false,
            has_user_token: false,
        }
    }

    #[test]
    fn invalidates_stale_pid_from_session_cache() {
        let tmp = std::env::temp_dir().join("spotapple_test_invalidate_pids.json");
        let _ = fs::remove_file(&tmp);
        let mut sc = SessionPlaylistCache::default();
        sc.insert(
            Some("sp_test_1"),
            1001,
            "Synthetic Song",
            "BADPID001".to_string(),
            &tmp,
        );
        assert_eq!(
            sc.lookup(Some("sp_test_1"), Some(1001), "Synthetic Song").as_deref(),
            Some("BADPID001")
        );
        sc.invalidate_pid("BADPID001", &tmp);
        assert_eq!(sc.lookup(Some("sp_test_1"), Some(1001), "Synthetic Song"), None);
        let _ = fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn feature_gate_preserves_legacy_when_disabled_and_enables_pipeline_when_on() {
        let legacy_cfg = Config::for_test("US", false);
        let legacy = SyncEngine::new(
            legacy_cfg,
            LibraryIndex::default(),
            CatalogResolver::new("US".into(), PathBuf::from("/tmp/spotapple_nonexistent_cache.json")),
            dummy_caps(),
        );
        assert!(legacy.diagnostics_snapshot().is_none());

        let exp_cfg = Config::for_test("US", true);
        let exp = SyncEngine::new(
            exp_cfg,
            LibraryIndex::default(),
            CatalogResolver::new("US".into(), PathBuf::from("/tmp/spotapple_nonexistent_cache.json")),
            dummy_caps(),
        );
        assert!(exp.diagnostics_snapshot().is_some());
    }
}
