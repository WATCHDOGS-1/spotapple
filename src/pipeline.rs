use crate::catalog::{self, CatalogMatch, CatalogResolver, LayeredResolveError};
use crate::config::{AxFallbackMode, Config};
use crate::library::LibraryIndex;
use crate::log;
use crate::macos::musickit::{self, MusicKitCapabilities, SwiftApiError};
use crate::macos::{applescript, ax};
use crate::normalize::{normalize_title, split_artists};
use crate::protocol::PrefetchTrack;
use crate::sync::SessionPlaylistCache;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackLifecycleState {
    Unknown,
    Resolving,
    Resolved,
    Staging,
    Ready,
    Playing,
    Failed,
    Cancelled,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadySource {
    LocalLibrary {
        persistent_id: String,
    },
    StagedPlaylist {
        persistent_id: String,
        catalog_id: Option<u64>,
        via_api: bool,
    },
}

impl ReadySource {
    pub fn persistent_id(&self) -> &str {
        match self {
            Self::LocalLibrary { persistent_id } => persistent_id,
            Self::StagedPlaylist { persistent_id, .. } => persistent_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticErrorKind {
    NetworkError,
    RateLimited,
    AuthUnavailable,
    AuthExpired,
    EntitlementMissing,
    NotFound,
    StalePersistentId,
    DeferredMusicBusy,
    FocusStealDetected,
    AxUnavailable,
    Timeout,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct PipelineCandidate {
    pub track_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: u64,
    pub priority: usize,
}

#[derive(Debug, Clone)]
pub struct TrackEntry {
    pub key: String,
    pub track_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: u64,
    pub state: TrackLifecycleState,
    pub priority: usize,
    pub queue_epoch: u64,
    pub in_window: bool,
    pub cancel_flag: Arc<AtomicBool>,
    pub catalog_match: Option<CatalogMatch>,
    pub ready_source: Option<ReadySource>,
    pub retry_count: u8,
    pub max_retries: u8,
    pub next_retry_after: Option<Instant>,
    pub last_error: Option<DiagnosticErrorKind>,
    pub resolve_ms: Option<u64>,
    pub stage_ms: Option<u64>,
    pub updated_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ResolveTask {
    pub key: String,
    pub track_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: u64,
    pub cancel_flag: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
pub struct StageTask {
    pub key: String,
    pub track_id: Option<String>,
    pub sp_title: String,
    pub sp_artist: String,
    pub catalog_match: CatalogMatch,
    pub cancel_flag: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LatencySummary {
    pub count: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PipelineDiagnosticsSnapshot {
    pub current_epoch: u64,
    pub total_entries: usize,
    pub state_counts: HashMap<String, usize>,
    pub dedup_hits: u64,
    pub cancellations: u64,
    pub library_hits: u64,
    pub ready_hits: u64,
    pub cold_misses: u64,
    pub stale_pid_recoveries: u64,
    pub network_failures: u64,
    pub rate_limits: u64,
    pub auth_expirations: u64,
    pub focus_steal_aborts: u64,
    pub ax_transition_invocations: u64,
    pub ax_background_invocations: u64,
    pub api_staging_attempts: u64,
    pub api_staging_successes: u64,
    pub api_recognition_timeouts: u64,
    pub ax_fallback_disabled: bool,
    pub api_auth_expired: bool,
    pub transition_dispatch_latency: LatencySummary,
    pub resolve_latency: LatencySummary,
    pub stage_latency: LatencySummary,
}

#[derive(Debug, Default)]
pub struct PipelineMetrics {
    pub dedup_hits: u64,
    pub cancellations: u64,
    pub library_hits: u64,
    pub ready_hits: u64,
    pub cold_misses: u64,
    pub stale_pid_recoveries: u64,
    pub network_failures: u64,
    pub rate_limits: u64,
    pub auth_expirations: u64,
    pub focus_steal_aborts: u64,
    pub ax_transition_invocations: u64,
    pub ax_background_invocations: u64,
    pub api_staging_attempts: u64,
    pub api_staging_successes: u64,
    pub api_recognition_timeouts: u64,
    transition_samples_ms: VecDeque<f64>,
    resolve_samples_ms: VecDeque<f64>,
    stage_samples_ms: VecDeque<f64>,
}

impl PipelineMetrics {
    fn push_sample(buf: &mut VecDeque<f64>, val: f64) {
        if buf.len() >= 256 {
            buf.pop_front();
        }
        buf.push_back(val);
    }

    pub fn record_transition_ms(&mut self, ms: f64) {
        Self::push_sample(&mut self.transition_samples_ms, ms);
    }

    pub fn record_resolve_ms(&mut self, ms: f64) {
        Self::push_sample(&mut self.resolve_samples_ms, ms);
    }

    pub fn record_stage_ms(&mut self, ms: f64) {
        Self::push_sample(&mut self.stage_samples_ms, ms);
    }

    pub fn summarize(samples: &VecDeque<f64>) -> LatencySummary {
        if samples.is_empty() {
            return LatencySummary::default();
        }
        let mut sorted: Vec<f64> = samples.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let p50 = sorted[(n - 1) * 50 / 100];
        let p95 = sorted[(n - 1) * 95 / 100];
        LatencySummary {
            count: n,
            min_ms: sorted[0],
            p50_ms: p50,
            p95_ms: p95,
            max_ms: sorted[n - 1],
        }
    }
}

pub fn make_canonical_key(track_id: Option<&str>, title: &str, artist: &str) -> (String, String) {
    let primary_artist = split_artists(artist)
        .into_iter()
        .next()
        .unwrap_or_else(|| normalize_title(artist));
    let ta_key = format!("ta:{}|{}", normalize_title(title), primary_artist);
    let primary = track_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| format!("sp:{id}"))
        .unwrap_or_else(|| ta_key.clone());
    (primary, ta_key)
}

pub fn is_valid_transition(from: TrackLifecycleState, to: TrackLifecycleState) -> bool {
    use TrackLifecycleState as S;
    if from == to {
        return true;
    }
    matches!(
        (from, to),
        (S::Unknown, S::Resolving | S::Ready | S::Cancelled | S::Failed | S::Unavailable)
            | (S::Resolving, S::Resolved | S::Ready | S::Unavailable | S::Failed | S::Cancelled)
            | (S::Resolved, S::Staging | S::Ready | S::Failed | S::Cancelled)
            | (S::Staging, S::Ready | S::Failed | S::Unavailable | S::Cancelled)
            | (S::Ready, S::Playing | S::Failed | S::Cancelled | S::Unknown)
            | (S::Playing, S::Ready | S::Failed | S::Cancelled | S::Unknown)
            | (S::Failed, S::Unknown | S::Resolving | S::Resolved | S::Staging | S::Ready | S::Cancelled)
            | (S::Cancelled, S::Unknown | S::Resolving | S::Resolved | S::Ready)
    )
}

#[derive(Debug)]
pub struct TrackStateMachine {
    entries: HashMap<String, TrackEntry>,
    ta_aliases: HashMap<String, String>,
    attempted_catalog_adds: std::collections::HashSet<u64>,
    active_key: Option<String>,
    current_epoch: u64,
    pub metrics: PipelineMetrics,
    pub ax_fallback_disabled: bool,
    pub api_auth_expired: bool,
}

impl Default for TrackStateMachine {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            ta_aliases: HashMap::new(),
            attempted_catalog_adds: std::collections::HashSet::new(),
            active_key: None,
            current_epoch: 0,
            metrics: PipelineMetrics::default(),
            ax_fallback_disabled: false,
            api_auth_expired: false,
        }
    }
}

impl TrackStateMachine {
    fn resolve_key(&self, track_id: Option<&str>, title: &str, artist: &str) -> (String, String) {
        let (canon, ta) = make_canonical_key(track_id, title, artist);
        if self.entries.contains_key(&canon) {
            return (canon, ta);
        }
        if let Some(existing) = self.ta_aliases.get(&ta) {
            if self.entries.contains_key(existing) {
                return (existing.clone(), ta);
            }
        }
        (canon, ta)
    }

    fn resume_target_state(entry: &TrackEntry) -> TrackLifecycleState {
        if entry.ready_source.is_some() {
            TrackLifecycleState::Ready
        } else if entry.catalog_match.is_some() {
            TrackLifecycleState::Resolved
        } else {
            TrackLifecycleState::Unknown
        }
    }

    fn set_state(entry: &mut TrackEntry, next: TrackLifecycleState) -> bool {
        if !is_valid_transition(entry.state, next) {
            return false;
        }
        entry.state = next;
        entry.updated_at = Instant::now();
        true
    }

    pub fn submit_window(
        &mut self,
        epoch: u64,
        candidates: Vec<PipelineCandidate>,
        window_limit: usize,
    ) {
        if epoch > self.current_epoch {
            self.current_epoch = epoch;
        }
        let target_epoch = self.current_epoch;
        let now = Instant::now();

        let mut keep_in_window: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(ref ak) = self.active_key {
            keep_in_window.insert(ak.clone());
        }

        for (idx, cand) in candidates.into_iter().take(window_limit).enumerate() {
            if cand.title.trim().is_empty() {
                continue;
            }
            let (key, ta_alias) =
                self.resolve_key(cand.track_id.as_deref(), &cand.title, &cand.artist);
            keep_in_window.insert(key.clone());
            self.ta_aliases.insert(ta_alias.clone(), key.clone());
            let desired_prio = cand.priority.saturating_add(1).min(idx + 1);

            if let Some(existing) = self.entries.get_mut(&key) {
                existing.in_window = true;
                existing.queue_epoch = target_epoch;
                if Some(&key) != self.active_key.as_ref() {
                    existing.priority = desired_prio;
                }
                if existing.track_id.is_none() && cand.track_id.is_some() {
                    existing.track_id = cand.track_id;
                }
                if existing.album.is_none() && cand.album.is_some() {
                    existing.album = cand.album;
                }
                if existing.duration_ms == 0 && cand.duration_ms > 0 {
                    existing.duration_ms = cand.duration_ms;
                }
                match existing.state {
                    TrackLifecycleState::Resolving
                    | TrackLifecycleState::Resolved
                    | TrackLifecycleState::Staging
                    | TrackLifecycleState::Ready
                    | TrackLifecycleState::Playing => {
                        self.metrics.dedup_hits += 1;
                    }
                    TrackLifecycleState::Cancelled => {
                        existing.cancel_flag = Arc::new(AtomicBool::new(false));
                        let target = Self::resume_target_state(existing);
                        let _ = Self::set_state(existing, target);
                    }
                    TrackLifecycleState::Failed => {
                        if existing.retry_count < existing.max_retries
                            && existing.next_retry_after.map_or(true, |t| now >= t)
                        {
                            existing.cancel_flag = Arc::new(AtomicBool::new(false));
                            let target = Self::resume_target_state(existing);
                            let _ = Self::set_state(existing, target);
                        }
                    }
                    TrackLifecycleState::Unknown | TrackLifecycleState::Unavailable => {}
                }
            } else {
                self.entries.insert(
                    key.clone(),
                    TrackEntry {
                        key,
                        track_id: cand.track_id,
                        title: cand.title,
                        artist: cand.artist,
                        album: cand.album,
                        duration_ms: cand.duration_ms,
                        state: TrackLifecycleState::Unknown,
                        priority: desired_prio,
                        queue_epoch: target_epoch,
                        in_window: true,
                        cancel_flag: Arc::new(AtomicBool::new(false)),
                        catalog_match: None,
                        ready_source: None,
                        retry_count: 0,
                        max_retries: 5,
                        next_retry_after: None,
                        last_error: None,
                        resolve_ms: None,
                        stage_ms: None,
                        updated_at: now,
                    },
                );
            }
        }

        // Cancel obsolete non-ready in-flight/pending tracks no longer in the rolling window.
        for (k, entry) in self.entries.iter_mut() {
            if !keep_in_window.contains(k) && entry.in_window {
                entry.in_window = false;
                if matches!(
                    entry.state,
                    TrackLifecycleState::Unknown
                        | TrackLifecycleState::Resolving
                        | TrackLifecycleState::Resolved
                        | TrackLifecycleState::Staging
                ) {
                    entry.cancel_flag.store(true, Ordering::Release);
                    if Self::set_state(entry, TrackLifecycleState::Cancelled) {
                        self.metrics.cancellations += 1;
                    }
                }
            }
        }

        // Prune very old cancelled/unavailable entries to keep memory bounded.
        if self.entries.len() > 2000 {
            self.entries.retain(|_, e| {
                e.in_window
                    || matches!(
                        e.state,
                        TrackLifecycleState::Ready | TrackLifecycleState::Playing
                    )
            });
            self.ta_aliases.retain(|_, v| self.entries.contains_key(v));
        }
    }

    pub fn set_active_track(
        &mut self,
        track_id: Option<&str>,
        title: &str,
        artist: &str,
        album: Option<&str>,
        duration_ms: u64,
    ) -> String {
        if let Some(prev_key) = self.active_key.take() {
            if let Some(prev) = self.entries.get_mut(&prev_key) {
                if prev.state == TrackLifecycleState::Playing {
                    let next = if prev.ready_source.is_some() {
                        TrackLifecycleState::Ready
                    } else {
                        TrackLifecycleState::Unknown
                    };
                    let _ = Self::set_state(prev, next);
                }
                prev.priority = prev.priority.max(1);
            }
        }

        let (key, ta) = self.resolve_key(track_id, title, artist);
        self.ta_aliases.insert(ta.clone(), key.clone());
        self.active_key = Some(key.clone());
        let now = Instant::now();

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.in_window = true;
            entry.priority = 0;
            entry.queue_epoch = self.current_epoch;
            if entry.track_id.is_none() {
                entry.track_id = track_id.map(str::to_string);
            }
            if entry.album.is_none() {
                entry.album = album.map(str::to_string);
            }
            if entry.duration_ms == 0 && duration_ms > 0 {
                entry.duration_ms = duration_ms;
            }
            if entry.state == TrackLifecycleState::Cancelled {
                entry.cancel_flag = Arc::new(AtomicBool::new(false));
                let next = Self::resume_target_state(entry);
                let _ = Self::set_state(entry, next);
            } else if entry.state == TrackLifecycleState::Failed {
                entry.cancel_flag = Arc::new(AtomicBool::new(false));
                entry.retry_count = 0;
                entry.next_retry_after = None;
                let next = Self::resume_target_state(entry);
                let _ = Self::set_state(entry, next);
            }
        } else {
            self.entries.insert(
                key.clone(),
                TrackEntry {
                    key: key.clone(),
                    track_id: track_id.map(str::to_string),
                    title: title.to_string(),
                    artist: artist.to_string(),
                    album: album.map(str::to_string),
                    duration_ms,
                    state: TrackLifecycleState::Unknown,
                    priority: 0,
                    queue_epoch: self.current_epoch,
                    in_window: true,
                    cancel_flag: Arc::new(AtomicBool::new(false)),
                    catalog_match: None,
                    ready_source: None,
                    retry_count: 0,
                    max_retries: 5,
                    next_retry_after: None,
                    last_error: None,
                    resolve_ms: None,
                    stage_ms: None,
                    updated_at: now,
                },
            );
        }
        key
    }

    pub fn get_entry(&self, key: &str) -> Option<&TrackEntry> {
        self.entries.get(key)
    }

    pub fn get_ready_source(&self, key: &str) -> Option<&ReadySource> {
        self.entries.get(key).and_then(|e| {
            if matches!(e.state, TrackLifecycleState::Ready | TrackLifecycleState::Playing) {
                e.ready_source.as_ref().filter(|s| !s.persistent_id().is_empty())
            } else {
                None
            }
        })
    }

    pub fn mark_ready(&mut self, key: &str, source: ReadySource, stage_ms: Option<u64>) -> bool {
        if source.persistent_id().is_empty() {
            return false;
        }
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        if entry.cancel_flag.load(Ordering::Acquire) && Some(key) != self.active_key.as_deref() {
            return false;
        }
        entry.ready_source = Some(source);
        entry.last_error = None;
        entry.stage_ms = stage_ms;
        if let Some(ms) = stage_ms {
            self.metrics.record_stage_ms(ms as f64);
        }
        Self::set_state(entry, TrackLifecycleState::Ready)
    }

    pub fn mark_playing(&mut self, key: &str) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        if entry.state != TrackLifecycleState::Ready && entry.state != TrackLifecycleState::Playing {
            return false;
        }
        if entry.ready_source.as_ref().map_or(true, |s| s.persistent_id().is_empty()) {
            return false;
        }
        Self::set_state(entry, TrackLifecycleState::Playing)
    }

    pub fn invalidate_stale_pid(&mut self, key: &str) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        entry.ready_source = None;
        entry.last_error = Some(DiagnosticErrorKind::StalePersistentId);
        self.metrics.stale_pid_recoveries += 1;
        let _ = Self::set_state(entry, TrackLifecycleState::Failed);
        if entry.retry_count < entry.max_retries {
            entry.retry_count += 1;
            entry.next_retry_after = Some(Instant::now() + Duration::from_millis(250));
            true
        } else {
            false
        }
    }

    pub fn pop_next_resolve(&mut self) -> Option<ResolveTask> {
        let now = Instant::now();
        let best_key = self
            .entries
            .values()
            .filter(|e| {
                e.in_window
                    && !e.cancel_flag.load(Ordering::Acquire)
                    && (e.state == TrackLifecycleState::Unknown
                        || (e.state == TrackLifecycleState::Failed
                            && e.catalog_match.is_none()
                            && e.retry_count < e.max_retries
                            && e.next_retry_after.map_or(true, |t| now >= t)))
            })
            .min_by_key(|e| (e.priority, e.updated_at))
            .map(|e| e.key.clone())?;

        let entry = self.entries.get_mut(&best_key)?;
        if entry.state == TrackLifecycleState::Failed {
            let _ = Self::set_state(entry, TrackLifecycleState::Unknown);
        }
        if !Self::set_state(entry, TrackLifecycleState::Resolving) {
            return None;
        }
        Some(ResolveTask {
            key: entry.key.clone(),
            track_id: entry.track_id.clone(),
            title: entry.title.clone(),
            artist: entry.artist.clone(),
            album: entry.album.clone(),
            duration_ms: entry.duration_ms,
            cancel_flag: Arc::clone(&entry.cancel_flag),
        })
    }

    pub fn complete_resolve(
        &mut self,
        key: &str,
        result: Result<Option<CatalogMatch>, DiagnosticErrorKind>,
        elapsed_ms: u64,
    ) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        if entry.state == TrackLifecycleState::Cancelled {
            return;
        }
        entry.resolve_ms = Some(elapsed_ms);
        self.metrics.record_resolve_ms(elapsed_ms as f64);

        match result {
            Ok(Some(cat)) => {
                entry.catalog_match = Some(cat);
                entry.last_error = None;
                let _ = Self::set_state(entry, TrackLifecycleState::Resolved);
            }
            Ok(None) => {
                entry.last_error = Some(DiagnosticErrorKind::NotFound);
                let _ = Self::set_state(entry, TrackLifecycleState::Unavailable);
            }
            Err(err) => {
                if err == DiagnosticErrorKind::Cancelled {
                    let _ = Self::set_state(entry, TrackLifecycleState::Cancelled);
                    return;
                }
                if err == DiagnosticErrorKind::AuthExpired {
                    self.api_auth_expired = true;
                    self.metrics.auth_expirations += 1;
                } else if err == DiagnosticErrorKind::RateLimited {
                    self.metrics.rate_limits += 1;
                } else if err == DiagnosticErrorKind::NetworkError {
                    self.metrics.network_failures += 1;
                }
                entry.last_error = Some(err);
                entry.retry_count = entry.retry_count.saturating_add(1);
                let backoff_ms = 1500u64.saturating_mul(1u64 << entry.retry_count.min(4));
                entry.next_retry_after = Some(Instant::now() + Duration::from_millis(backoff_ms));
                let _ = Self::set_state(entry, TrackLifecycleState::Failed);
            }
        }
    }

    pub fn pop_next_stage(&mut self) -> Option<StageTask> {
        let now = Instant::now();
        let best_key = self
            .entries
            .values()
            .filter(|e| {
                e.in_window
                    && !e.cancel_flag.load(Ordering::Acquire)
                    && e.catalog_match.is_some()
                    && (e.state == TrackLifecycleState::Resolved
                        || (e.state == TrackLifecycleState::Failed
                            && e.retry_count < e.max_retries
                            && e.next_retry_after.map_or(true, |t| now >= t)
                            && e.last_error != Some(DiagnosticErrorKind::FocusStealDetected)))
            })
            .min_by_key(|e| (e.priority, e.updated_at))
            .map(|e| e.key.clone())?;

        let entry = self.entries.get_mut(&best_key)?;
        if entry.state == TrackLifecycleState::Failed {
            let _ = Self::set_state(entry, TrackLifecycleState::Resolved);
        }
        let cat = entry.catalog_match.clone()?;
        if !Self::set_state(entry, TrackLifecycleState::Staging) {
            return None;
        }
        Some(StageTask {
            key: entry.key.clone(),
            track_id: entry.track_id.clone(),
            sp_title: entry.title.clone(),
            sp_artist: entry.artist.clone(),
            catalog_match: cat,
            cancel_flag: Arc::clone(&entry.cancel_flag),
        })
    }

    pub fn next_resolve_wait(&self) -> Option<Duration> {
        let now = Instant::now();
        self.entries
            .values()
            .filter(|e| {
                e.in_window
                    && !e.cancel_flag.load(Ordering::Acquire)
                    && e.state == TrackLifecycleState::Failed
                    && e.catalog_match.is_none()
                    && e.retry_count < e.max_retries
            })
            .filter_map(|e| e.next_retry_after)
            .map(|t| t.saturating_duration_since(now))
            .min()
    }

    pub fn next_stage_wait(&self) -> Option<Duration> {
        let now = Instant::now();
        self.entries
            .values()
            .filter(|e| {
                e.in_window
                    && !e.cancel_flag.load(Ordering::Acquire)
                    && e.catalog_match.is_some()
                    && e.state == TrackLifecycleState::Failed
                    && e.retry_count < e.max_retries
                    && e.last_error != Some(DiagnosticErrorKind::FocusStealDetected)
            })
            .filter_map(|e| e.next_retry_after)
            .map(|t| t.saturating_duration_since(now))
            .min()
    }

    /// Defers staging when Music.app is temporarily frontmost or hidden without burning retries or disabling AX fallback.
    pub fn defer_stage(&mut self, key: &str, delay: Duration) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        if entry.state == TrackLifecycleState::Cancelled {
            return;
        }
        entry.last_error = Some(DiagnosticErrorKind::DeferredMusicBusy);
        entry.next_retry_after = Some(Instant::now() + delay);
        let _ = Self::set_state(entry, TrackLifecycleState::Failed);
    }

    pub fn fail_stage(&mut self, key: &str, err: DiagnosticErrorKind) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        if err == DiagnosticErrorKind::Cancelled {
            let _ = Self::set_state(entry, TrackLifecycleState::Cancelled);
            return;
        }
        if err == DiagnosticErrorKind::DeferredMusicBusy {
            self.defer_stage(key, Duration::from_millis(1200));
            return;
        }
        if err == DiagnosticErrorKind::FocusStealDetected {
            self.ax_fallback_disabled = true;
            self.metrics.focus_steal_aborts += 1;
        } else if err == DiagnosticErrorKind::AuthExpired {
            self.api_auth_expired = true;
            self.metrics.auth_expirations += 1;
        }
        entry.last_error = Some(err);
        entry.retry_count = entry.retry_count.saturating_add(1);
        let backoff_ms = 1000u64
            .saturating_mul(1u64 << entry.retry_count.min(4))
            .min(10_000);
        entry.next_retry_after = Some(Instant::now() + Duration::from_millis(backoff_ms));
        let _ = Self::set_state(entry, TrackLifecycleState::Failed);
    }

    pub fn diagnostics_snapshot(&self) -> PipelineDiagnosticsSnapshot {
        let mut state_counts: HashMap<String, usize> = HashMap::new();
        for e in self.entries.values() {
            let label = format!("{:?}", e.state);
            *state_counts.entry(label).or_insert(0) += 1;
        }
        PipelineDiagnosticsSnapshot {
            current_epoch: self.current_epoch,
            total_entries: self.entries.len(),
            state_counts,
            dedup_hits: self.metrics.dedup_hits,
            cancellations: self.metrics.cancellations,
            library_hits: self.metrics.library_hits,
            ready_hits: self.metrics.ready_hits,
            cold_misses: self.metrics.cold_misses,
            stale_pid_recoveries: self.metrics.stale_pid_recoveries,
            network_failures: self.metrics.network_failures,
            rate_limits: self.metrics.rate_limits,
            auth_expirations: self.metrics.auth_expirations,
            focus_steal_aborts: self.metrics.focus_steal_aborts,
            ax_transition_invocations: self.metrics.ax_transition_invocations,
            ax_background_invocations: self.metrics.ax_background_invocations,
            api_staging_attempts: self.metrics.api_staging_attempts,
            api_staging_successes: self.metrics.api_staging_successes,
            api_recognition_timeouts: self.metrics.api_recognition_timeouts,
            ax_fallback_disabled: self.ax_fallback_disabled,
            api_auth_expired: self.api_auth_expired,
            transition_dispatch_latency: PipelineMetrics::summarize(
                &self.metrics.transition_samples_ms,
            ),
            resolve_latency: PipelineMetrics::summarize(&self.metrics.resolve_samples_ms),
            stage_latency: PipelineMetrics::summarize(&self.metrics.stage_samples_ms),
        }
    }
}

pub struct RollingPipeline {
    config: Config,
    caps: MusicKitCapabilities,
    pub state_machine: Arc<StdMutex<TrackStateMachine>>,
    library: Arc<RwLock<LibraryIndex>>,
    catalog: Arc<Mutex<CatalogResolver>>,
    session_cache: Arc<Mutex<SessionPlaylistCache>>,
    music_ui_lock: Arc<Mutex<()>>,
    temp_pids_path: PathBuf,
    stage_gen: Arc<AtomicU64>,
    live_resolving: Arc<AtomicBool>,
    api_playlist_id: Arc<Mutex<Option<String>>>,
    work_notify: Arc<Notify>,
    ready_notify: Arc<Notify>,
    shutdown: Arc<AtomicBool>,
}

impl RollingPipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        caps: MusicKitCapabilities,
        library: Arc<RwLock<LibraryIndex>>,
        catalog: Arc<Mutex<CatalogResolver>>,
        session_cache: Arc<Mutex<SessionPlaylistCache>>,
        music_ui_lock: Arc<Mutex<()>>,
        stage_gen: Arc<AtomicU64>,
        live_resolving: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let temp_pids_path = config.temp_pids_path.clone();
        Arc::new(Self {
            config,
            caps,
            state_machine: Arc::new(StdMutex::new(TrackStateMachine::default())),
            library,
            catalog,
            session_cache,
            music_ui_lock,
            temp_pids_path,
            stage_gen,
            live_resolving,
            api_playlist_id: Arc::new(Mutex::new(None)),
            work_notify: Arc::new(Notify::new()),
            ready_notify: Arc::new(Notify::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn spawn_workers(self: &Arc<Self>) {
        let resolve_sem = Arc::new(Semaphore::new(2));

        // Resolver dispatcher
        let p_res = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if p_res.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let (task_opt, retry_wait) = {
                    let mut sm = p_res.state_machine.lock().unwrap();
                    let t = sm.pop_next_resolve();
                    let w = if t.is_none() { sm.next_resolve_wait() } else { None };
                    (t, w)
                };
                let Some(task) = task_opt else {
                    let sleep_dur = retry_wait
                        .unwrap_or_else(|| Duration::from_secs(5))
                        .max(Duration::from_millis(40))
                        .min(Duration::from_secs(5));
                    tokio::select! {
                        _ = p_res.work_notify.notified() => {}
                        _ = tokio::time::sleep(sleep_dur) => {}
                    }
                    continue;
                };
                let Ok(permit) = resolve_sem.clone().acquire_owned().await else {
                    break;
                };
                let pipe = Arc::clone(&p_res);
                tokio::spawn(async move {
                    let _permit = permit;
                    pipe.run_resolve_task(task).await;
                });
            }
        });

        // Serialized background staging worker (REST API recognition or focus-safe background AX)
        let p_stg = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if p_stg.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let (task_opt, retry_wait) = {
                    let mut sm = p_stg.state_machine.lock().unwrap();
                    let t = sm.pop_next_stage();
                    let w = if t.is_none() { sm.next_stage_wait() } else { None };
                    (t, w)
                };
                let Some(task) = task_opt else {
                    let sleep_dur = retry_wait
                        .unwrap_or_else(|| Duration::from_secs(5))
                        .max(Duration::from_millis(40))
                        .min(Duration::from_secs(5));
                    tokio::select! {
                        _ = p_stg.work_notify.notified() => {}
                        _ = tokio::time::sleep(sleep_dur) => {}
                    }
                    continue;
                };
                p_stg.run_stage_task(task).await;
            }
        });
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.work_notify.notify_waiters();
        self.ready_notify.notify_waiters();
    }

    pub async fn submit_prefetch_batch(&self, epoch: u64, tracks: Vec<PrefetchTrack>) {
        if tracks.is_empty() {
            return;
        }
        let mut cands = Vec::with_capacity(tracks.len());
        let mut ready_lib_hits: Vec<(String, String)> = Vec::new();
        let mut ready_session_hits: Vec<(String, String)> = Vec::new();
        let mut queue_panel_count = 0usize;

        {
            let lib = self.library.read().await;
            let sc = self.session_cache.lock().await;
            for (idx, t) in tracks.into_iter().enumerate() {
                if t.title.trim().is_empty() {
                    continue;
                }
                if t.source.as_deref() == Some("queue_panel") {
                    queue_panel_count += 1;
                }
                let prio = t.queue_position.unwrap_or(idx);
                let (key, _) =
                    make_canonical_key(t.track_id.as_deref(), &t.title, &t.artist);
                if let Some((lib_t, _)) =
                    lib.find_best_match(&t.title, &t.artist, t.album.as_deref(), t.duration_ms)
                {
                    ready_lib_hits.push((key, lib_t.persistent_id.clone()));
                } else if let Some(pid) = sc.lookup(t.track_id.as_deref(), None, &t.title) {
                    ready_session_hits.push((key, pid));
                }
                cands.push(PipelineCandidate {
                    track_id: t.track_id,
                    title: t.title,
                    artist: t.artist,
                    album: t.album,
                    duration_ms: t.duration_ms,
                    priority: prio,
                });
            }
        }

        {
            let mut sm = self.state_machine.lock().unwrap();
            sm.submit_window(epoch, cands, self.config.prefetch_window);
            for (key, pid) in ready_lib_hits {
                sm.mark_ready(&key, ReadySource::LocalLibrary { persistent_id: pid }, Some(0));
            }
            for (key, pid) in ready_session_hits {
                sm.mark_ready(
                    &key,
                    ReadySource::StagedPlaylist {
                        persistent_id: pid,
                        catalog_id: None,
                        via_api: false,
                    },
                    Some(0),
                );
            }
        }
        if queue_panel_count > 0 {
            log::verbose(&format!(
                "[PIPELINE] Epoch {epoch}: queued {queue_panel_count} tracks from Spotify Queue panel"
            ));
        }
        self.work_notify.notify_waiters();
    }

    pub fn on_playback_started(&self) {
        self.work_notify.notify_waiters();
    }

    pub fn promote_active_track(
        &self,
        track_id: Option<&str>,
        title: &str,
        artist: &str,
        album: Option<&str>,
        duration_ms: u64,
    ) -> String {
        let key = {
            let mut sm = self.state_machine.lock().unwrap();
            sm.set_active_track(track_id, title, artist, album, duration_ms)
        };
        self.work_notify.notify_waiters();
        key
    }

    pub fn lookup_ready_by_metadata(
        &self,
        track_id: Option<&str>,
        title: &str,
        artist: &str,
    ) -> Option<(String, ReadySource)> {
        let sm = self.state_machine.lock().unwrap();
        let (resolved_key, _) = sm.resolve_key(track_id, title, artist);
        sm.get_ready_source(&resolved_key)
            .cloned()
            .map(|src| (resolved_key, src))
    }

    pub async fn wait_until_ready_or_terminal(
        &self,
        key: &str,
        active_gen: &AtomicU64,
        my_gen: u64,
        timeout: Duration,
    ) -> Option<ReadySource> {
        let deadline = Instant::now() + timeout;
        loop {
            if active_gen.load(Ordering::Acquire) != my_gen || self.shutdown.load(Ordering::Acquire)
            {
                return None;
            }
            {
                let sm = self.state_machine.lock().unwrap();
                if let Some(entry) = sm.get_entry(key) {
                    if matches!(
                        entry.state,
                        TrackLifecycleState::Ready | TrackLifecycleState::Playing
                    ) {
                        if let Some(ref src) = entry.ready_source {
                            return Some(src.clone());
                        }
                    }
                    if entry.state == TrackLifecycleState::Unavailable
                        || (entry.state == TrackLifecycleState::Failed
                            && entry.retry_count >= entry.max_retries)
                    {
                        return None;
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(250)), self.ready_notify.notified()).await;
        }
    }

    async fn run_resolve_task(&self, task: ResolveTask) {
        let start = Instant::now();
        if task.cancel_flag.load(Ordering::Acquire) {
            let mut sm = self.state_machine.lock().unwrap();
            sm.complete_resolve(&task.key, Err(DiagnosticErrorKind::Cancelled), 0);
            self.ready_notify.notify_waiters();
            return;
        }

        // Check local library again in case of refresh
        {
            let lib = self.library.read().await;
            if let Some((lib_t, _)) = lib.find_best_match(
                &task.title,
                &task.artist,
                task.album.as_deref(),
                task.duration_ms,
            ) {
                let mut sm = self.state_machine.lock().unwrap();
                sm.mark_ready(
                    &task.key,
                    ReadySource::LocalLibrary {
                        persistent_id: lib_t.persistent_id.clone(),
                    },
                    Some(start.elapsed().as_millis() as u64),
                );
                self.ready_notify.notify_waiters();
                return;
            }
        }

        // Check persistent catalog cache first
        let cached = {
            let guard = self.catalog.lock().await;
            guard.get_cached(task.track_id.as_deref(), &task.title, &task.artist)
        };
        if let Some(hit) = cached {
            let mut sm = self.state_machine.lock().unwrap();
            sm.complete_resolve(
                &task.key,
                Ok(Some(hit)),
                start.elapsed().as_millis() as u64,
            );
            self.work_notify.notify_waiters();
            return;
        }

        while self.live_resolving.load(Ordering::Acquire) {
            if task.cancel_flag.load(Ordering::Acquire) {
                let mut sm = self.state_machine.lock().unwrap();
                sm.complete_resolve(&task.key, Err(DiagnosticErrorKind::Cancelled), 0);
                return;
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        }

        let (client, country) = {
            let guard = self.catalog.lock().await;
            (guard.client(), guard.country().to_string())
        };
        let mut api_expired = {
            let sm = self.state_machine.lock().unwrap();
            sm.api_auth_expired
        };
        let was_api_expired = api_expired;

        let res = catalog::resolve_remote_layered(
            &client,
            &country,
            &task.title,
            &task.artist,
            task.album.as_deref(),
            task.duration_ms,
            Some(&self.caps),
            self.config.experimental_musickit,
            self.config.experimental_api_staging,
            &mut api_expired,
        )
        .await;

        if !was_api_expired && api_expired {
            let mut sm = self.state_machine.lock().unwrap();
            sm.api_auth_expired = true;
            sm.metrics.auth_expirations += 1;
        }

        let elapsed = start.elapsed().as_millis() as u64;
        if task.cancel_flag.load(Ordering::Acquire) {
            let mut sm = self.state_machine.lock().unwrap();
            sm.complete_resolve(&task.key, Err(DiagnosticErrorKind::Cancelled), elapsed);
            return;
        }

        match res {
            Ok(Some(found)) => {
                {
                    let mut guard = self.catalog.lock().await;
                    guard.put_cached(
                        task.track_id.as_deref(),
                        &task.title,
                        &task.artist,
                        found.clone(),
                    );
                    guard.save_cache_if_dirty();
                }
                let mut sm = self.state_machine.lock().unwrap();
                sm.complete_resolve(&task.key, Ok(Some(found)), elapsed);
                self.work_notify.notify_waiters();
            }
            Ok(None) => {
                let mut sm = self.state_machine.lock().unwrap();
                sm.complete_resolve(&task.key, Ok(None), elapsed);
                self.ready_notify.notify_waiters();
            }
            Err(LayeredResolveError::RateLimited) => {
                let mut sm = self.state_machine.lock().unwrap();
                sm.complete_resolve(&task.key, Err(DiagnosticErrorKind::RateLimited), elapsed);
                self.ready_notify.notify_waiters();
            }
            Err(LayeredResolveError::Network(_)) => {
                let mut sm = self.state_machine.lock().unwrap();
                sm.complete_resolve(&task.key, Err(DiagnosticErrorKind::NetworkError), elapsed);
                self.ready_notify.notify_waiters();
            }
        }
    }

    async fn run_stage_task(&self, task: StageTask) {
        let start = Instant::now();
        if task.cancel_flag.load(Ordering::Acquire) {
            let mut sm = self.state_machine.lock().unwrap();
            sm.fail_stage(&task.key, DiagnosticErrorKind::Cancelled);
            self.ready_notify.notify_waiters();
            return;
        }

        // 1. Check SessionPlaylistCache & verify Music.app still recognizes that persistent ID
        let existing_pid = {
            let sc = self.session_cache.lock().await;
            sc.lookup(
                task.track_id.as_deref(),
                Some(task.catalog_match.track_id),
                &task.catalog_match.track_name,
            )
            .or_else(|| sc.lookup(task.track_id.as_deref(), Some(task.catalog_match.track_id), &task.sp_title))
        };
        if let Some(pid) = existing_pid {
            if applescript::verify_temp_playlist_track(&pid).await.unwrap_or(false) {
                let mut sm = self.state_machine.lock().unwrap();
                sm.mark_ready(
                    &task.key,
                    ReadySource::StagedPlaylist {
                        persistent_id: pid,
                        catalog_id: Some(task.catalog_match.track_id),
                        via_api: false,
                    },
                    Some(start.elapsed().as_millis() as u64),
                );
                self.ready_notify.notify_waiters();
                return;
            }
            let mut sc = self.session_cache.lock().await;
            sc.invalidate_pid(&pid, &self.temp_pids_path);
        }

        // 1b. Scan ALL tracks in zzzSpotAppleCache BEFORE adding, so we never re-add an existing track
        // and trigger Music.app's "duplicates being added to the playlist" modal dialog.
        if let Some(found_pid) = find_existing_temp_playlist_pid(&task).await {
            let mut sc = self.session_cache.lock().await;
            sc.insert(
                task.track_id.as_deref(),
                task.catalog_match.track_id,
                &task.catalog_match.track_name,
                found_pid.clone(),
                &self.temp_pids_path,
            );
            let mut sm = self.state_machine.lock().unwrap();
            sm.mark_ready(
                &task.key,
                ReadySource::StagedPlaylist {
                    persistent_id: found_pid,
                    catalog_id: Some(task.catalog_match.track_id),
                    via_api: false,
                },
                Some(start.elapsed().as_millis() as u64),
            );
            self.ready_notify.notify_waiters();
            return;
        }

        // Never re-click "Add to Playlist -> zzzSpotAppleCache" for a catalog ID we already added once.
        let already_clicked_add = {
            let sm = self.state_machine.lock().unwrap();
            sm.attempted_catalog_adds.contains(&task.catalog_match.track_id)
        };
        if already_clicked_add {
            let mut sm = self.state_machine.lock().unwrap();
            sm.fail_stage(&task.key, DiagnosticErrorKind::Timeout);
            self.ready_notify.notify_waiters();
            return;
        }

        // 2. Preferred path: Apple Music REST API playlist insertion + async Music.app recognition polling
        let (api_expired, ax_disabled) = {
            let sm = self.state_machine.lock().unwrap();
            (sm.api_auth_expired, sm.ax_fallback_disabled)
        };
        if self.config.experimental_api_staging && !api_expired && self.caps.can_use_api_staging() {
            match self.try_api_stage_and_recognize(&task, start).await {
                Ok(Some(pid)) => {
                    let mut sc = self.session_cache.lock().await;
                    sc.insert(
                        task.track_id.as_deref(),
                        task.catalog_match.track_id,
                        &task.catalog_match.track_name,
                        pid.clone(),
                        &self.temp_pids_path,
                    );
                    let mut sm = self.state_machine.lock().unwrap();
                    sm.mark_ready(
                        &task.key,
                        ReadySource::StagedPlaylist {
                            persistent_id: pid,
                            catalog_id: Some(task.catalog_match.track_id),
                            via_api: true,
                        },
                        Some(start.elapsed().as_millis() as u64),
                    );
                    self.ready_notify.notify_waiters();
                    return;
                }
                Ok(None) => {}
                Err(err) => {
                    if err == DiagnosticErrorKind::AuthExpired {
                        let mut sm = self.state_machine.lock().unwrap();
                        sm.api_auth_expired = true;
                        sm.metrics.auth_expirations += 1;
                    }
                    if self.config.experimental_ax_fallback == AxFallbackMode::Off || ax_disabled {
                        let mut sm = self.state_machine.lock().unwrap();
                        sm.fail_stage(&task.key, err);
                        self.ready_notify.notify_waiters();
                        return;
                    }
                }
            }
        }

        // 3. Fallback path: background-only AX/URL staging with strict focus preservation guard
        if self.config.experimental_ax_fallback == AxFallbackMode::Off || ax_disabled {
            let mut sm = self.state_machine.lock().unwrap();
            sm.fail_stage(&task.key, DiagnosticErrorKind::AxUnavailable);
            self.ready_notify.notify_waiters();
            return;
        }

        if !ax::is_process_trusted() {
            let mut sm = self.state_machine.lock().unwrap();
            sm.fail_stage(&task.key, DiagnosticErrorKind::AxUnavailable);
            self.ready_notify.notify_waiters();
            return;
        }

        match self.try_background_ax_stage(&task).await {
            Ok(pid) => {
                let mut sc = self.session_cache.lock().await;
                sc.insert(
                    task.track_id.as_deref(),
                    task.catalog_match.track_id,
                    &task.catalog_match.track_name,
                    pid.clone(),
                    &self.temp_pids_path,
                );
                let mut sm = self.state_machine.lock().unwrap();
                sm.mark_ready(
                    &task.key,
                    ReadySource::StagedPlaylist {
                        persistent_id: pid,
                        catalog_id: Some(task.catalog_match.track_id),
                        via_api: false,
                    },
                    Some(start.elapsed().as_millis() as u64),
                );
                self.ready_notify.notify_waiters();
            }
            Err(err) => {
                let mut sm = self.state_machine.lock().unwrap();
                sm.fail_stage(&task.key, err);
                self.ready_notify.notify_waiters();
            }
        }
    }

    async fn try_api_stage_and_recognize(
        &self,
        task: &StageTask,
        _start: Instant,
    ) -> Result<Option<String>, DiagnosticErrorKind> {
        {
            let mut sm = self.state_machine.lock().unwrap();
            sm.metrics.api_staging_attempts += 1;
        }
        let cached_pl = { self.api_playlist_id.lock().await.clone() };
        let res = musickit::api_stage_track_to_playlist(
            task.catalog_match.track_id,
            cached_pl.as_deref(),
        )
        .await;

        let pl_id = match res {
            Ok(id) => id,
            Err(SwiftApiError::PlaylistNotFound) => {
                *self.api_playlist_id.lock().await = None;
                musickit::api_stage_track_to_playlist(task.catalog_match.track_id, None)
                    .await
                    .map_err(map_swift_err)?
            }
            Err(e) => return Err(map_swift_err(e)),
        };

        if !pl_id.is_empty() {
            *self.api_playlist_id.lock().await = Some(pl_id);
        }

        // Poll Music.app asynchronously for cloud-library playlist recognition before marking READY.
        for delay_ms in [150u64, 300, 500, 800, 1200, 1500] {
            if task.cancel_flag.load(Ordering::Acquire) {
                return Err(DiagnosticErrorKind::Cancelled);
            }
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if let Ok(Some((pid, _))) =
                applescript::find_temp_playlist_recent(&task.catalog_match.track_name).await
            {
                if applescript::verify_temp_playlist_track(&pid)
                    .await
                    .unwrap_or(false)
                {
                    let mut sm = self.state_machine.lock().unwrap();
                    sm.metrics.api_staging_successes += 1;
                    return Ok(Some(pid));
                }
            }
        }

        let mut sm = self.state_machine.lock().unwrap();
        sm.metrics.api_recognition_timeouts += 1;
        Err(DiagnosticErrorKind::Timeout)
    }

    async fn try_background_ax_stage(&self, task: &StageTask) -> Result<String, DiagnosticErrorKind> {
        let _ui_guard = self.music_ui_lock.lock().await;
        if task.cancel_flag.load(Ordering::Acquire) {
            return Err(DiagnosticErrorKind::Cancelled);
        }
        if applescript::is_music_frontmost() || applescript::is_music_hidden() {
            return Err(DiagnosticErrorKind::DeferredMusicBusy);
        }
        if applescript::music_browser_window_count().await.unwrap_or(0) == 0 {
            return Err(DiagnosticErrorKind::DeferredMusicBusy);
        }

        {
            let mut sm = self.state_machine.lock().unwrap();
            sm.metrics.ax_background_invocations += 1;
        }

        let my_sgen = self.stage_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let front_before = applescript::frontmost_pid();

        if applescript::open_catalog_url_background_safe(&task.catalog_match.music_url)
            .await
            .is_err()
        {
            return Err(DiagnosticErrorKind::DeferredMusicBusy);
        }

        if applescript::is_music_frontmost() {
            tokio::time::sleep(Duration::from_millis(45)).await;
        }
        if applescript::is_music_frontmost()
            || (front_before > 0
                && applescript::frontmost_pid() != front_before
                && applescript::is_music_frontmost())
        {
            log::verbose("[GUARD] Music.app active after URL navigation; deferring AX staging cleanly");
            return Err(DiagnosticErrorKind::DeferredMusicBusy);
        }

        let title = task.catalog_match.track_name.clone();
        let artist = task.catalog_match.artist_name.clone();
        let dur = task.catalog_match.duration_ms;
        let gen_ref = Arc::clone(&self.stage_gen);
        let ax_res = tokio::task::spawn_blocking(move || {
            ax::stage_catalog_track_background_only(&title, &artist, dur, &gen_ref, my_sgen)
        })
        .await;

        if applescript::is_music_frontmost() {
            tokio::time::sleep(Duration::from_millis(45)).await;
            if applescript::is_music_frontmost() {
                log::verbose("[GUARD] Music.app active during AX staging; deferring cleanly");
                return Err(DiagnosticErrorKind::DeferredMusicBusy);
            }
        }

        match ax_res {
            Ok(Ok(ax::CatalogPlayTrigger::AddedToTempPlaylist)) => {
                let mut sm = self.state_machine.lock().unwrap();
                sm.attempted_catalog_adds.insert(task.catalog_match.track_id);
            }
            Ok(Err(ax::AxPlayError::FocusStolen)) | Ok(Err(ax::AxPlayError::DeferredBusy)) => {
                return Err(DiagnosticErrorKind::DeferredMusicBusy);
            }
            Ok(Err(ax::AxPlayError::Cancelled)) => {
                return Err(DiagnosticErrorKind::Cancelled);
            }
            _ => return Err(DiagnosticErrorKind::Timeout),
        }

        for step in 0..45 {
            if task.cancel_flag.load(Ordering::Acquire)
                || self.stage_gen.load(Ordering::Acquire) != my_sgen
            {
                return Err(DiagnosticErrorKind::Cancelled);
            }
            if let Some(pid) = find_existing_temp_playlist_pid(task).await {
                return Ok(pid);
            }
            let wait_ms = if step < 8 { 40 } else { 75 };
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }

        Err(DiagnosticErrorKind::Timeout)
    }
}

async fn find_existing_temp_playlist_pid(task: &StageTask) -> Option<String> {
    if let Ok(Some((pid, _))) = applescript::find_temp_playlist_match(
        &task.catalog_match.track_name,
        &task.catalog_match.artist_name,
        task.catalog_match.duration_ms,
    )
    .await
    {
        return Some(pid);
    }
    if let Ok(Some((pid, _))) =
        applescript::find_temp_playlist_match(&task.sp_title, &task.sp_artist, 0).await
    {
        return Some(pid);
    }
    None
}

fn map_swift_err(e: SwiftApiError) -> DiagnosticErrorKind {
    match e {
        SwiftApiError::EntitlementMissing => DiagnosticErrorKind::EntitlementMissing,
        SwiftApiError::AuthUnavailable => DiagnosticErrorKind::AuthUnavailable,
        SwiftApiError::AuthDenied | SwiftApiError::AuthExpired => DiagnosticErrorKind::AuthExpired,
        SwiftApiError::RateLimited => DiagnosticErrorKind::RateLimited,
        SwiftApiError::PlaylistNotFound | SwiftApiError::NetworkError(_) => {
            DiagnosticErrorKind::NetworkError
        }
        SwiftApiError::Other(_) => DiagnosticErrorKind::NetworkError,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: Option<&str>, title: &str, artist: &str, prio: usize) -> PipelineCandidate {
        PipelineCandidate {
            track_id: id.map(str::to_string),
            title: title.to_string(),
            artist: artist.to_string(),
            album: None,
            duration_ms: 180_000,
            priority: prio,
        }
    }

    #[test]
    fn deduplicates_and_prioritizes_closest_to_playback() {
        let mut sm = TrackStateMachine::default();
        sm.submit_window(
            1,
            vec![
                cand(Some("t1"), "Synthetic One", "Artist A", 0),
                cand(Some("t2"), "Synthetic Two", "Artist B", 1),
            ],
            8,
        );
        // Submit overlapping window with reversed duplicate + new closer item
        sm.submit_window(
            2,
            vec![
                cand(Some("t0"), "Synthetic Zero", "Artist Z", 0),
                cand(Some("t2"), "Synthetic Two", "Artist B", 1),
                cand(Some("t1"), "Synthetic One", "Artist A", 2),
            ],
            8,
        );
        // Urgent active track gets priority 0
        let active_key = sm.set_active_track(Some("t_now"), "Synthetic Now", "Artist N", None, 200_000);
        let first = sm.pop_next_resolve().expect("should pick urgent active first");
        assert_eq!(first.key, active_key);

        let second = sm.pop_next_resolve().expect("should pick priority 1 next");
        assert_eq!(second.track_id.as_deref(), Some("t0"));

        // Re-submitting same epoch must deduplicate active/resolving track rather than creating duplicates
        sm.submit_window(
            3,
            vec![
                cand(Some("t0"), "Synthetic Zero", "Artist Z", 0),
                cand(Some("t2"), "Synthetic Two", "Artist B", 1),
            ],
            8,
        );
        assert!(sm.metrics.dedup_hits >= 1);
    }

    #[test]
    fn cancels_obsolete_work_and_preserves_ready_entries() {
        let mut sm = TrackStateMachine::default();
        sm.submit_window(
            1,
            vec![
                cand(Some("t_ready"), "Synthetic Ready", "Artist R", 0),
                cand(Some("t_drop"), "Synthetic Drop", "Artist D", 1),
            ],
            8,
        );
        let (ready_key, _) = make_canonical_key(Some("t_ready"), "Synthetic Ready", "Artist R");
        assert!(sm.mark_ready(
            &ready_key,
            ReadySource::StagedPlaylist {
                persistent_id: "ABC123DEF456".to_string(),
                catalog_id: Some(12345),
                via_api: false,
            },
            Some(42),
        ));

        let resolving = sm.pop_next_resolve().expect("t_drop should pop");
        assert_eq!(resolving.track_id.as_deref(), Some("t_drop"));

        // Queue changes completely to t_new
        sm.submit_window(2, vec![cand(Some("t_new"), "Synthetic New", "Artist N", 0)], 8);

        assert!(resolving.cancel_flag.load(Ordering::Acquire));
        assert_eq!(
            sm.get_entry(&resolving.key).unwrap().state,
            TrackLifecycleState::Cancelled
        );
        assert_eq!(
            sm.get_entry(&ready_key).unwrap().state,
            TrackLifecycleState::Ready
        );
        assert!(sm.metrics.cancellations >= 1);
    }

    #[test]
    fn handles_stale_persistent_ids_bounded_retries_and_empty_pid_guard() {
        let mut sm = TrackStateMachine::default();
        let key = sm.set_active_track(Some("t_stale"), "Synthetic Stale", "Artist S", None, 190_000);
        // Empty persistent ID must NEVER be marked READY
        assert!(!sm.mark_ready(
            &key,
            ReadySource::StagedPlaylist {
                persistent_id: "".to_string(),
                catalog_id: Some(99),
                via_api: true,
            },
            Some(10),
        ));
        assert_ne!(sm.get_entry(&key).unwrap().state, TrackLifecycleState::Ready);

        // Valid persistent ID marks Ready -> Playing
        assert!(sm.mark_ready(
            &key,
            ReadySource::StagedPlaylist {
                persistent_id: "VALIDPID1234".to_string(),
                catalog_id: Some(99),
                via_api: true,
            },
            Some(10),
        ));
        assert!(sm.mark_playing(&key));

        // Stale PID invalidation triggers bounded retries and stops after max_retries (5)
        for _ in 0..5 {
            assert!(sm.invalidate_stale_pid(&key));
        }
        assert!(!sm.invalidate_stale_pid(&key));
        assert_eq!(sm.metrics.stale_pid_recoveries, 6);
        assert_eq!(
            sm.get_entry(&key).unwrap().last_error,
            Some(DiagnosticErrorKind::StalePersistentId)
        );
    }

    #[test]
    fn disables_api_on_auth_expiry_and_ax_on_focus_steal() {
        let mut sm = TrackStateMachine::default();
        let k1 = sm.set_active_track(Some("t_auth"), "Synthetic Auth", "Artist A", None, 180_000);
        let _ = sm.pop_next_resolve();
        sm.complete_resolve(&k1, Err(DiagnosticErrorKind::AuthExpired), 12);
        assert!(sm.api_auth_expired);
        assert_eq!(sm.metrics.auth_expirations, 1);

        let k2 = sm.set_active_track(Some("t_ax"), "Synthetic AX", "Artist B", None, 180_000);
        let _ = sm.pop_next_resolve();
        sm.complete_resolve(
            &k2,
            Ok(Some(CatalogMatch {
                track_id: 4242,
                collection_id: 111,
                track_name: "Synthetic AX".to_string(),
                artist_name: "Artist B".to_string(),
                duration_ms: 180_000,
                music_url: "music://music.apple.com/us/album/111?i=4242".to_string(),
                score: 0.99,
            })),
            20,
        );
        let _ = sm.pop_next_stage().expect("should pop for staging");
        sm.fail_stage(&k2, DiagnosticErrorKind::DeferredMusicBusy);
        assert!(!sm.ax_fallback_disabled);
        assert!(sm.next_stage_wait().is_some());

        sm.entries.get_mut(&k2).unwrap().next_retry_after = None;
        let _ = sm.pop_next_stage().expect("deferred track should retry");
        sm.fail_stage(&k2, DiagnosticErrorKind::FocusStealDetected);
        assert!(sm.ax_fallback_disabled);
        assert_eq!(sm.metrics.focus_steal_aborts, 1);
    }

    #[tokio::test]
    async fn rolling_pipeline_prepares_library_and_cached_tracks_ahead_of_transition() {
        use crate::library::LibraryTrack;

        let cfg = Config::for_test("US", true);
        let caps = MusicKitCapabilities {
            status: "ok".to_string(),
            has_musickit_entitlement: false,
            music_authorization_status: "authorized".to_string(),
            music_library_read_available: true,
            music_library_write_available: false,
            system_music_player_available: false,
            has_developer_token: false,
            has_user_token: false,
        };
        let lib = LibraryIndex::from_tracks(vec![LibraryTrack {
            persistent_id: "LIBSYNTH001".to_string(),
            name: "Synthetic Library Ready".to_string(),
            artist: "Synthetic Artist".to_string(),
            duration_ms: 190_000,
            norm_title: normalize_title("Synthetic Library Ready"),
        }]);
        let cat = CatalogResolver::new(
            "US".into(),
            std::env::temp_dir().join("spotapple_test_pipe_cat.json"),
        );
        let sc = SessionPlaylistCache::default();
        let pipeline = RollingPipeline::new(
            cfg,
            caps,
            Arc::new(RwLock::new(lib)),
            Arc::new(Mutex::new(cat)),
            Arc::new(Mutex::new(sc)),
            Arc::new(Mutex::new(())),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        pipeline
            .submit_prefetch_batch(
                1,
                vec![PrefetchTrack {
                    track_id: Some("sp_lib_1".to_string()),
                    title: "Synthetic Library Ready".to_string(),
                    artist: "Synthetic Artist".to_string(),
                    album: None,
                    duration_ms: 190_000,
                    queue_position: Some(0),
                    source: Some("queue_panel".to_string()),
                }],
            )
            .await;

        let found = pipeline.lookup_ready_by_metadata(
            Some("sp_lib_1"),
            "Synthetic Library Ready",
            "Synthetic Artist",
        );
        assert!(matches!(
            found,
            Some((_, ReadySource::LocalLibrary { persistent_id })) if persistent_id == "LIBSYNTH001"
        ));
    }
}
