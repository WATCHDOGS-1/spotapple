# Changelog

## alpha6.0 (2026-11-28)

- **Experimental Rolling-Prefetch & Background-Staging Pipeline (`--experimental-prefetch`):** Added a feature-gated `TrackStateMachine` (`UNKNOWN -> RESOLVING -> RESOLVED -> STAGING -> READY -> PLAYING`, plus `FAILED`, `CANCELLED`, `UNAVAILABLE`) and `RollingPipeline` background worker (`src/pipeline.rs`). Separates discovery/resolution/staging from playback transitions so normal track changes never run `open_catalog_url()` or Accessibility automation (`0` transition AX invocations).
- **Strict 5-Before / 10-After Window & Duplicate-Dialog Prevention (`src/cdp.rs`, `src/macos/applescript.rs`, `src/macos/ax.rs`, `src/pipeline.rs`):** Bounded rolling prefetch strictly to at most 5 tracks before and 10 tracks after the active track (`--prefetch-window` default `15`), upgraded `zzzSpotAppleCache` lookups to scan the entire playlist with title+artist+duration scoring before staging, deduplicated repeat AX add clicks per Apple catalog ID, and added automatic `Skip`/`Cancel` dismissal if Music.app ever opens the `"duplicates being added to the playlist"` modal sheet.
- **Queue-Aware Continuous Upcoming Track Detector (`src/cdp.rs`, `src/protocol.rs`):** Upgraded the Spotify Web observer to scan continuously across Spotify's Queue panel (`queue_panel`), tracks immediately after (`tracklist_after_current`) and just above (`tracklist_nearby_above`) the playing row, plus visible viewport rows (`viewport`), triggered on track changes, passive `scroll` events, DOM mutations, and a 3s rolling rescan loop so nearby un-staged songs never stop entering `zzzSpotAppleCache`.
- **Non-Stalling Retry & Deferral Scheduler (`src/pipeline.rs`, `src/config.rs`):** Made experimental rolling prefetch default in `v0.6.0` (with `--legacy` still preserved), expanded the default window to 16 tracks, added timed backoff wakeups so staging workers never sleep indefinitely across transient errors, and split transient `DeferredMusicBusy` (when `Music.app` is temporarily active/hidden) from genuine mid-operation focus steals.
- **Native Swift MusicKit, Keychain & Apple Music API Bridge (`src/macos/musickit_bridge.swift`, `src/macos/musickit.rs`, `build.rs`):** Added a Swift interop layer that checks `com.apple.developer.musickit` entitlements at runtime (fast-skipping when unentitled without breaking zero-credential iTunes/storefront search), manages optional Apple Music Developer & User Tokens in macOS Keychain (`com.spotapple.app`), and supports optional Apple Music REST API playlist staging with async `Music.app` recognition polling.
- **Focus-Preservation Guards & AppleEvent Timeout Hardening (`src/macos/applescript.m`, `src/macos/applescript.rs`, `src/macos/ax.rs`):** Added `with timeout of 2 seconds` (`3 seconds` for `play`) to prevent 120-second default AppleEvent stalls, removed redundant upfront `get_status()` IPC on non-initial experimental transitions, and enforced background-only AX guards that disable AX fallback if `Music.app` ever activates or unhides.
- **Synthetic & Live-IPC Benchmark Suite (`src/benchmark.rs`):** Added `--benchmark`, `--benchmark-json`, and `--benchmark-live-catalog` to verify MusicKit capability behavior, lookup latencies, state machine invariants, AppleScript IPC timing, and zero focus stealing using synthetic fixtures only. See [EXPERIMENTAL_PREFETCH.md](EXPERIMENTAL_PREFETCH.md).

## alpha5.1 (2026-11-27)

- **Removed Built-In Ad-Blocking (Legal Compliance):** Removed all CDP URL blocking (`Network.setBlockedURLs`, `Network.enable`, URL blocklists) and cosmetic ad-hiding CSS from `src/cdp.rs`; SpotApple now cleanly pauses `Music.app` during Spotify Free ads without altering network requests.
- **Standard-API-First Spotify Web Observer (No `window.fetch` Hook):** Removed `window.fetch` monkey-patching and private Pathfinder JSON parsing; promoted W3C `MediaSession` (`metadata`, `playbackState`, `setPositionState`), `HTMLMediaElement`, `document.title`, and semantic ARIA/route selectors (`a[href*="/track/"]`, `[role="slider"]`) as primary signals so Spotify web-client redesigns don't break core sync.
- **Cross-Session `--keep-staged` Cache & SwiftUI Fallback:** Added `--keep-staged` (`SPOTAPPLE_KEEP_STAGED=1`) to preserve and hydrate `zzzSpotAppleCache` across restarts for zero-AX repeat playback, plus SwiftUI `AXScrollArea` container & `AXConfirm`/`AXPress` row fallbacks in `ax.rs`.

## alpha5.0 (2026-11-27)

- **Persistent Local Code Signing (No More CDHash TCC Re-Grants):** Updated `scripts/build_app.sh` to auto-bootstrap and reuse a persistent local Code Signing certificate (`SpotApple Local Signing` in `login.keychain-db`, or `SPOTAPPLE_SIGN_IDENTITY` override, with `--ad-hoc` fallback). Designated Requirements stay pinned to `identifier "com.spotapple.app" and certificate leaf = H"..."` across rebuilds instead of volatile per-build `CDHash`es.
- **Hardened, Locale-Resilient `Music.app` Accessibility (`ax.rs`):** Replaced English-only & fixed-depth `AXTable` assumptions with `AXIdentifier`-first discovery (`trackTable`, `actionButton`, `favoriteBtn`, `secondaryLine`, `trackNumber`, `play`), multi-container (`AXRows` / `AXTable` / `AXList` / `AXGroup`) fallback up to depth 14, disc-divider filtering so single-track releases always fast-click header `play`, track duration disambiguation, `AXShowMenu` fallback, recursive popup/submenu expansion, and unbounded `CFString` reads.
- **Signing-Aware Accessibility Prompt & Live Library Refresh:** Added runtime `SecCodeCopySelf` / `SecCodeCopyDesignatedRequirement` inspection in `menubar.m` so the Accessibility guide reflects whether the running build is cert-pinned or ad-hoc, plus a **Refresh Apple Music Library** menu action and immediate catalog preemption + iTunes HTTP 403 storefront web fallback.

## alpha4.0 (2026-11-27)

- **Background `zzzSpotAppleCache` Pre-Staging:** Added silent background staging (`ax::stage_catalog_track_blocking`, `music_ui_lock`, `stage_gen`, and `spotapple_is_music_frontmost`) that pre-populates up to `6` upcoming non-library tracks from the current playlist/search into `zzzSpotAppleCache` while `Music.app` stays in the background, turning subsequent clicks from `2–4s` into `~8–35ms` direct AppleScript playback.
- **Viewport-First Prefetch Ordering & Priority Gate:** Sorted currently visible Spotify rows ahead of offscreen rows in `collectAndSendPrefetch`, lowered DOM prefetch debounce to `100–120ms`, and added `live_resolving` gating so background HTTP workers yield to urgent live track resolution.
- **Non-Play Temp Playlist Finder:** Split `find_temp_playlist_recent` (scanning the last 8 items without starting playback) from `find_and_play_temp_playlist_recent` for clean background staging.

## alpha3.0 (2026-11-27)

- **Eliminated Phantom / Backwards Seek Rubberbanding:** Removed `pastTrackStart` `<audio>.seeked` trigger and stopped overwriting UI scrubber positions with stale `<audio>.currentTime`. Now reads exact CSS `--progress-bar-transform` percentage, snapshots pre-scrub position at `pointerdown`, tracks document-wide `pointerup` drags, filters end-of-track jumps (`duration - 2.5s`), and debounces duplicate seeks in `SyncEngine`.
- **Spotify Pathfinder `fetch` Interceptor + Playlist DOM Fix:** Updated `extractTrackFromRow` for Spotify's current `[aria-colindex="2"]` / `[data-encore-id="text"]` playlist rows (plus `album` extraction) and wrapped `window.fetch` to extract tracks directly from Search/Playlist/Album API responses before DOM render.
- **Parallel Latest-Wins Prefetch & HTTP/2 Warmup:** Replaced the serial prefetch loop with a generation-cancelled 4-worker concurrent prefetcher (`prefetch_gen` + `Semaphore(4)`) plus startup `itunes.apple.com` connection warmup (`spawn_warmup`), fast `0.84` threshold short-circuiting, and tighter `12ms`/`25ms` AX/AppleScript polling.
- **Accessibility Watcher & Setup Panel:** Prevented silent `open_catalog_url` album jumps when Accessibility is revoked on rebuilds; added a floating non-blocking setup guide (`-` remove old entry, `+` add `SpotApple.app`) paired with a 1.2s `NSTimer` polling `AXIsProcessTrusted()` to auto-dismiss and activate once granted.

## alpha2.0 (2026-11-27)

- **Resolved Rubberbanding & Restarts:** Eliminated periodic background drift-seeks and startup `align_position_when_ready` snaps; added `TrackKey::primary_artist` + JS `isSameTrack` guard so transient Spotify DOM/ID flickers never restart `Music.app`.
- **Isolated Chrome Controller:** Launches Google Chrome (`SpotifyWebProfile`) exclusively (no Brave Browser window) with CDP playback state observation.
- **Fixed `"Opens Album Doesn't Play Song"` Bug:** Stopped relying on `More -> Play Next` when `Music.app` is `stopped`; lowered `More` `AXPress` timeout from `0.25s` to `0.08s`, restored `collect_texts` depth `6`, and added direct `zzzSpotAppleCache` playlist insertion + `play` + session caching.
- **Temporary Apple Music Playlist Lifecycle:** Creates and clears `zzzSpotAppleCache` on open and shutdown, cleaning up non-favourited temporary catalog track additions tracked in `temp_playlist_pids.json`.

## alpha1.0 (2026-11-27)

- Initial standalone macOS `.app` release (`SpotApple.app`).
