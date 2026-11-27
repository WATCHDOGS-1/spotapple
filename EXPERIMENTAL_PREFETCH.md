# SpotApple Experimental Rolling-Prefetch & Background-Staging Architecture

> **Branch:** `experiment/rolling-prefetch-music-staging`  
> **Status:** Enabled by default in `v0.6.2` (`alpha6.2`). Use `--legacy` (or `SPOTAPPLE_EXPERIMENTAL_PREFETCH=0` / `SPOTAPPLE_LEGACY=1`) to run the original sync implementation.

---

## 1. Architecture Overview

When `--experimental-prefetch` is enabled, SpotApple separates **background preparation** from **playback transitions**:

```text
Spotify Web CDP Monitor (MediaSession + DOM Queue / Tracklist Anchor)
    │
    ▼
Rolling Upcoming Track Detector (queue_panel → tracklist_after_current → viewport)
    │
    ▼
Track Lifecycle State Machine (TrackStateMachine)
  UNKNOWN → RESOLVING → RESOLVED → STAGING → READY → PLAYING
  (with FAILED, CANCELLED, UNAVAILABLE + priority scheduling & dedup)
    │
    ├─► Local Library Lookup (LibraryIndex in-memory) ──────────────────────┐
    │                                                                        ▼
    ├─► Persistent Catalog Cache + Layered Resolver                     READY Queue
    │   (MusicKit if entitled → Apple Music API if Keychain token →       │
    │    public iTunes Search + storefront web fallback)                     │
    │                                                                        ▼
    └─► Serialized Background Staging Worker                         Zero-AX Playback
        1) Apple Music REST API playlist insert + async Music.app     Transition Dispatch
           recognition polling (requires Keychain Dev + User tokens)   (NSAppleScript by
        2) Focus-guarded background AX/URL staging fallback            persistent ID)
           (auto-disables if Music.app activates or is hidden)
```

**Core invariant:** Normal playback transitions (`sync_new_track_experimental`) never call `open_catalog_url()` or `AXUIElement` automation. On a cold miss where a track is not `READY` yet, `Music.app` pauses cleanly, promotes the track to priority `0` in the background pipeline, and begins playback once background staging acquires and verifies a playable `persistent ID`.

---

## 2. MusicKit & Apple Music API Layering (`src/macos/musickit_bridge.swift`)

Verified directly against macOS SDK `MusicKit.framework` and `com.apple.Music.sdef` on macOS:

| Capability | Paid Developer Entitlement Needed? | Status on macOS | Behavior in SpotApple |
| --- | --- | --- | --- |
| `MusicCatalogSearchRequest` | **Yes** (`com.apple.developer.musickit`) | Returns `.permissionDenied` without entitlement | Probed via `SecCodeCopySigningInformation`; skipped in `<1 ms` (`EntitlementMissing`) when unentitled and falls back to REST API / Rust iTunes resolver |
| `MusicLibraryRequest<Song>` | No (TCC Media Library access) | Read-only (`macOS 14.0+`) | Probed in capability check |
| `MusicLibrary.add` / `createPlaylist` | N/A | `@available(macOS, unavailable)` | Unavailable on macOS per SDK |
| `SystemMusicPlayer` | N/A | `@available(macOS, unavailable)` | Unavailable on macOS; `Music.app` remains playback engine |
| Apple Music REST API (`/v1/catalog`, `/v1/me/library/playlists`) | Optional Developer JWT + Music User Token | Works without paid Xcode entitlement if tokens supplied | Optional tokens stored in macOS Keychain (`com.spotapple.app`); never hardcoded or logged |
| Public iTunes Search & Apple Music storefront search | **No** | Available out of the box | Zero-credential default resolver (`src/catalog.rs`) |

### Keychain Secret Management (Optional API Layer)

Tokens are never stored in config files, environment exports in repo, or logs. Manage them in macOS Keychain via stdin:

```bash
# Inspect capability & Keychain status (prints booleans only, never token text)
spotapple --apple-auth-status

# Store optional tokens securely in macOS Keychain
printf '%s' "$APPLE_DEV_TOKEN" | spotapple --set-apple-developer-token-stdin
printf '%s' "$APPLE_USER_TOKEN" | spotapple --set-apple-user-token-stdin

# Remove tokens
spotapple --clear-apple-tokens
```

---

## 3. Feature Flags & CLI Options

- `--experimental-prefetch` (`SPOTAPPLE_EXPERIMENTAL_PREFETCH=1`): Enable rolling prefetch pipeline & zero-AX transitions (default in `v0.6.2`).
- `--legacy` (`SPOTAPPLE_LEGACY=1`): Force original `SyncEngine` behavior.
- `--prefetch-window <N>` (`SPOTAPPLE_PREFETCH_WINDOW=N`, default `15`): Lookahead tracks kept active (`1..=15`, covering up to 10 songs after + 5 songs before the active track).
- `--ax-fallback <auto|on|off>` (`SPOTAPPLE_EXPERIMENTAL_AX_FALLBACK`): Controls background-only AX staging fallback (`off` disables AX entirely).
- `--api-staging` / `--no-api-staging`: Toggle Apple Music REST API staging when Keychain tokens are present.
- `--musickit-catalog` / `--no-musickit-catalog`: Toggle Swift `MusicKit` catalog search when entitled.
- `--benchmark` / `--benchmark-json` / `--benchmark-live-catalog`: Run the synthetic & live-IPC benchmark and focus-stealing verification suite.

---

## 4. Measured Benchmarks & Focus Verification

Measured with `./target/release/spotapple --benchmark --benchmark-live-catalog` and `--benchmark-json --benchmark-live-catalog` using synthetic fixtures and live `Music.app` AppleScript IPC (no personal library data or listening history collected):

- **Unit & integration tests (`cargo test`):** 22 passed, 0 failed.
- **Native Swift capability probe:** `28.3–49.8 ms`; `MusicCatalogSearchRequest` unentitled fast-reject `0.44–0.61 ms` (`EntitlementMissing`); `music_library_write_available=false`, `system_music_player_available=false`.
- **In-memory lookup & state machine (`n=200`):**
  - 2,000-track synthetic `LibraryIndex` match: `p50 = 0.0048–0.0058 ms`, `p95 = 0.0060 ms`, `max = 0.0118–0.0199 ms`.
  - `READY` / `SessionPlaylistCache` lookup: `p50 = 0.0001 ms`, `p95 = 0.0001–0.0002 ms`.
  - State machine orchestration cycle (dedup, cancellation, stale-PID recovery): `66.6–72.1 µs`, `transition_ax_calls = 0`.
- **Live `Music.app` AppleScript IPC (`n=15` each) & AppleEvent timeout hardening:**
  - Before adding `with timeout of 2 seconds` in `applescript.m`/`.rs`, a transient AppleEvent stall blocked `NSAppleScript` for `120,033.9 ms` (`120s` default OS timeout).
  - After adding `with timeout of 2 seconds` and removing the redundant upfront `get_status()` on non-initial experimental transitions:
    - `get_status` IPC (warm run): `min = 19.21 ms`, `p50 = 20.48 ms`, `p95 = 35.88 ms`, `max = 41.42 ms` (earlier run caught one `2.05 s` tail spike capped by the 2s timeout instead of 120s).
    - `verify_temp_playlist_track` IPC: `min = 9.35–10.92 ms`, `p50 = 13.40–13.44 ms`, `p95 = 20.00–20.17 ms`, `max = 29.36–37.57 ms`.
    - `applescript_ipc_errors = 0`.
- **Focus-stealing verification:**
  - `frontmost_before == frontmost_after` (`com.apple.Safari`), `music_activated_count = 0`, `music_unhid_count = 0`, `background_guard_ok = true`.
  - Separate PoC testing `open location` without `[first unhide]` confirmed `Music.app` does not activate (`isActive = false`), though macOS unhides a hidden `Music.app` (`isHidden: true -> false`). Consequently, `open_catalog_url_background_safe` refuses background navigation whenever `Music.app` is hidden, frontmost, or has `0` browser windows, and `ax::stage_catalog_track_background_only` immediately cancels and disables AX fallback if `Music.app` ever activates.
- **Public HTTP catalog lookup (synthetic fixed test tracks):**
  - Cold connection: `209.4–306.5 ms` (`score = 1.00`).
  - Warm HTTP/2 connections: `61.3–71.1 ms` (`score = 1.00`).
