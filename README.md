<div align="center">
  <img src="assets/logo.png" width="128" height="128" alt="SpotApple Logo" />
  <h1>SpotApple</h1>
  <p><strong>UMMM I LIKE APPLE MUSIC's AUDIO QUALITY AND SPOTIFY's ALGO SO I WAS LIKE WHY DON'T I COMBINE BOTH</strong></p>
</div>

SpotApple (`v1.0.0`) turns that exact thought into a fast native macOS menu bar app built in Rust, Objective-C/AppKit, and Swift. It opens a muted Chrome `--app` window running `open.spotify.com` for Spotify's algorithm, search, and playlists side-by-side with Apple's native `Music.app` in lossless & Hi-Res audio.

---

## Platform Support & Roadmap

- **macOS (`macOS 13.0+`):** Available now (`v1.0.0` — major release).
- **Windows (`Windows 10 / 11`):** **Coming soon** — a native Windows edition is on the roadmap and will drop soon, bringing the same muted Spotify Web controller synced directly to the native Apple Music app on Windows.

---

## Recommended First Step: Transfer Your Playlists

Before using SpotApple for daily listening, **transfer your existing playlists from Spotify into Apple Music using Apple Music's native import/transfer feature** (and vice versa if you already curate playlists in Apple Music and want Spotify's recommendations, mixes, and search in sync):

- **Why it makes playback much faster:** SpotApple indexes your entire Apple Music library (`library playlist 1`) in memory at startup. Any existing track already in your Apple Music library matches locally and starts playing directly by `persistent ID` via `NSAppleScript` in `~20–50ms`—no catalog search, no Accessibility UI navigation, and no waiting for background pre-staging.
- **Keep both libraries aligned:** Importing your Spotify playlists into Apple Music (and syncing Apple Music playlists back to Spotify if needed) ensures your existing songs play near-instantly right away, while `zzzSpotAppleCache` handles brand-new discoveries seamlessly in the background.

---

## Features

- **Native Apple Music Playback (`Music.app`):** Streams matching songs in lossless/Hi-Res directly from your Apple Music library or the Apple Music catalog.
- **Persistent Local Code Signing (`v0.5.x`):** `build_app.sh` automatically creates and reuses a local `SpotApple Local Signing` certificate in your Login Keychain (`identifier "com.spotapple.app" and certificate leaf = ...`) instead of ephemeral ad-hoc `CDHash`es—so Accessibility & Automation permissions survive future rebuilds without re-adding the app.
- **Side-by-Side Resizable Layout (`v1.0.0`):** Opens Spotify Chrome (`--window-position`/`--window-size` + CDP `Browser.setWindowBounds`) alongside the full native Apple Music (`Music.app`) window with a **Arrange Spotify + Apple Music** menu action—no Mini Player, and both windows stay freely user-resizable.
- **Zero-Focus Background Playback (`v1.0.0`):** Dispatches Apple Music catalog URLs via `NSWorkspaceOpenConfiguration` (`activates = NO`) paired with a `FocusGuard` observer and in-app background `AXSearchField` fallback so new songs never steal focus from Spotify or other apps.
- **Fast `amp-api` + Rolling Prefetch Engine (`v1.0.0`):** Combines single-hop public `amp-api.music.apple.com` + SSR catalog resolution with a 5-before/10-after rolling lookahead queue, duplicate-playlist sheet auto-dismissal, and optional Swift `MusicKit`/Keychain integration. See [EXPERIMENTAL_PREFETCH.md](EXPERIMENTAL_PREFETCH.md).
- **Zero-Rubberband Starts & Explicit Scrubbing (`v1.0.0`):** Eliminates startup/buffer seek jumps so Apple Music starts smoothly without rubberbanding, snapping only on deliberate manual timeline scrubs (`>= 4.5s` by default after playback settles).
- **Standard-API-First Spotify Sync (`v0.5.1+`):** Observes playback primarily through W3C web standards (`navigator.mediaSession.metadata`, `playbackState`, `setPositionState`, `HTMLMediaElement`, and `document.title`) with semantic link/slider fallbacks (`a[href*="/track/"]`, `[role="slider"]`)—no `window.fetch` monkey-patching and no CDP network blocking.
- **Hardened `Music.app` Accessibility Engine (`v0.5.x`):** Prioritizes locale-independent `AXIdentifier`s (`trackTable`, `actionButton`, `favoriteBtn`, `secondaryLine`, `play`), multi-container (`AXTable` / `AXList` / `AXScrollArea` / `AXRows`) traversal, disc-divider filtering for singles, duration disambiguation, `AXShowMenu` / `AXConfirm` fallback, and recursive `Add to Playlist` submenu expansion.
- **Live Library Refresh & `--keep-staged` Mode (`v0.5.x`):** Includes a **Refresh Apple Music Library** menu bar action to pick up newly added Apple Music tracks immediately without restarting, throttled prefetch concurrency with `music.apple.com` storefront fallback on iTunes HTTP 403, and optional `--keep-staged` (`SPOTAPPLE_KEEP_STAGED=1`) to reuse `zzzSpotAppleCache` across restarts with zero Accessibility UI clicks.
- **Background `zzzSpotAppleCache` Pre-Staging:** Resolves visible Spotify playlist/search rows via a lightweight `100ms` semantic DOM observer and silently pre-stages upcoming non-library tracks into `zzzSpotAppleCache` while `Music.app` stays in the background (`~8–35ms` playback dispatch on click instead of `2–5s`).
- **Preemptive Sync Engine:** Live clicks preempt background HTTP prefetch (`live_resolving`) and background UI staging (`stage_gen`) within `12ms` so Apple Music responds immediately to whatever song you clicked last.
- **Zero-Rubberband Seek & Track Sync:** Ignores phantom `<audio>.seeked` / buffer-recovery jumps from the muted Chrome player, snapping `Music.app` only on explicit user scrubs (`pointerdown` / `pointerup` / arrow keys) using W3C `MediaSession` position state and exact progress-bar fractions.
- **Isolated Chrome Profile & Clean Ad Handling:** Launches Google Chrome (`SpotifyWebProfile`, `--mute-audio`) cleanly without modifying network traffic; automatically pauses `Music.app` during Spotify Free ads and resumes when your next song starts.
- **Automatic Cleanup (Default):** Creates and clears temporary entries in `zzzSpotAppleCache` on startup and clean quit (removing non-favorited temporary library additions tracked in `temp_playlist_pids.json`), unless `--keep-staged` is enabled.

---

## No Built-In Ad-Blocking (Legal Notice)

SpotApple ships **without any built-in ad-blocking, tracker blocking, or network request interception** for legal and platform-compliance reasons. During Spotify Free ads, SpotApple simply pauses `Music.app` until music playback resumes.

If you want to add custom local ad-blocking or browser extensions to your own private local build, ask your own AI coding assistant (such as **Antigravity**, **Claude**, or **Codex**) to add it locally for your personal setup.

---

## How Latency Works

| Playback Path | IPC Dispatch Time | What Happens |
| --- | --- | --- |
| **Apple Music Library Match** | `~20–50ms` | Matched locally in memory (`by_norm_title` + duration/artist scoring) and played directly via `NSAppleScript` by `persistent ID`. |
| **Pre-Staged Catalog Track (`zzzSpotAppleCache`)** | `~8–35ms` | Already resolved & staged in background behind Chrome; plays directly by `persistent ID` with zero UI navigation. |
| **Cold Un-Staged Catalog Track** | `~2–5s` | Resolves against public `itunes.apple.com` / `music.apple.com`, opens `music://music.apple.com/...`, triggers row/menu playback via macOS Accessibility, and caches the PID for instant repeat play. |

> **OS Note:** Apple `Music.app` does not expose a sub-millisecond programmatic API. Direct Apple Events (`NSAppleScript`) dispatch takes `~8–35ms`, followed by macOS HLS codec/network buffer startup (`~250–500ms`) inside `Music.app`. See [KNOWN_ISSUES.md](KNOWN_ISSUES.md) for details.

---

## Privacy & Security

- **Local-First Architecture:** Your Apple Music library index (`osascript` JXA in-memory only), Spotify Chrome session (`~/Library/Application Support/SpotApple/SpotifyWebProfile`), match cache (`catalog_cache.json`), and logs stay strictly on your Mac. SpotApple does not block or intercept network requests in Chrome, and includes no telemetry, analytics, or third-party backend servers.
- **Network Destinations:**
  - `open.spotify.com` (inside Chrome's isolated app profile)
  - Public `https://amp-api.music.apple.com`, `https://music.apple.com/.../search`, `https://itunes.apple.com/search`, and `https://itunes.apple.com/lookup` over TLS (`rustls`)
  - Localhost-only Chrome DevTools WebSocket (`127.0.0.1:<ephemeral_port>`)
- **Hardened Input & Origin Guards:**
  - Observer script reads standard playback state (`MediaSession`, `HTMLMediaElement`, `document.title`) and is restricted to `*.spotify.com` origins in normal mode.
  - Apple Music catalog URLs are strictly validated against `music://music.apple.com/` and `music://itunes.apple.com/` schemes before `open location`.
  - AppleScript strings strip control characters and escape quotes/backslashes; persistent IDs are strictly sanitized before interpolation.

---

## Requirements

- **macOS 13.0+**
- **Apple Music (`Music.app`)** signed in with an active subscription
- **Google Chrome** installed (used for native Widevine Web playback + CDP state observation; falls back to Microsoft Edge if Chrome is absent)
- **Building from source:** Xcode Command Line Tools (`xcode-select --install`) and Rust (`cargo`)

---

## Build & Install

```bash
git clone https://github.com/WATCHDOGS-1/spotapple.git
cd spotapple
./scripts/build_app.sh
```

`build_app.sh` runs unit tests (`cargo test`), compiles the release binary (`cargo build --release`), bundles `/Applications/SpotApple.app`, and signs it with a persistent local Code Signing certificate (`SpotApple Local Signing` in your Login Keychain, auto-created once if missing).

Unlike ad-hoc signing (`codesign -s -`), a persistent local certificate pins TCC permissions to `identifier "com.spotapple.app" and certificate leaf = H"..."` instead of each build's ephemeral `CDHash`, so **Accessibility and Automation permissions survive future rebuilds without re-adding the app**.

Launch SpotApple from **Applications** or Spotlight (do not open `SpotifyWebProfile` manually). Sign into Spotify once inside SpotApple's Chrome window.

---

## Accessibility Permission (One-Time Setup)

Playing or pre-staging brand-new non-library catalog tracks inside `Music.app` still uses macOS Accessibility (Apple does not expose a public AppleScript, URL-autoplay, or free MusicKit API to start un-library catalog playback inside `Music.app`), while existing Apple Music library tracks and already-staged `zzzSpotAppleCache` tracks play directly via `NSAppleScript` without touching the UI.

1. Open **System Settings → Privacy & Security → Accessibility**.
2. Enable **SpotApple** (or click **`+`** to add `/Applications/SpotApple.app`).
3. If you are upgrading from an older **ad-hoc** build, select the old **SpotApple** entry, click **`−`** to remove it, and add `/Applications/SpotApple.app` once — all subsequent `./scripts/build_app.sh` rebuilds reuse the same signing certificate and preserve this grant automatically.

SpotApple polls `AXIsProcessTrusted()` automatically and dismisses its floating setup window as soon as permission is active.

---

## CLI Options & Local Storage

When running the binary directly:

```text
spotapple [OPTIONS]
  -c, --country <CODE>    Apple Music 2-letter storefront (auto-detected from macOS locale)
  -d, --drift <SECS>      Large-seek resync threshold in seconds (default: 4.5)
  --keep-staged           Keep zzzSpotAppleCache across restarts (zero-AX repeat plays)
  -v, --verbose           Verbose event/search logging
  -h, --help              Show help
```

Local files stored outside the repository:
- Chrome profile: `~/Library/Application Support/SpotApple/SpotifyWebProfile`
- Catalog URL cache & staged PIDs: `~/Library/Caches/SpotApple/catalog_cache.json`, `~/Library/Caches/SpotApple/temp_playlist_pids.json`
- Rotating log (2 MB cap): `~/Library/Logs/SpotApple/spotapple.log`

---

## Documentation

- [CHANGELOG.md](CHANGELOG.md) — Release notes (`v1.0.0`)
- [KNOWN_ISSUES.md](KNOWN_ISSUES.md) — OS/latency boundaries and local signing notes
- [EXPERIMENTAL_PREFETCH.md](EXPERIMENTAL_PREFETCH.md) — Experimental rolling-prefetch, MusicKit/API bridge, and benchmark architecture (`--experimental-prefetch`)
- [LICENSE](LICENSE) — MIT License
