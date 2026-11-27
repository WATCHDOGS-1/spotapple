# Known Issues

## Physical / OS Boundaries (`alpha6.0`)

1. **`< 1 ms` Total Latency Is Physically Impossible Over Apple Events & HLS Streaming:**
   - Pre-staged `zzzSpotAppleCache` tracks and local Apple Music library tracks trigger `Music.app` playback in `~8–35ms` of AppleScript IPC, after which Apple `Music.app` takes its own network/codec startup time to decode lossless audio.
   - An un-staged catalog song clicked immediately before background staging completes still requires `~2–5s` for remote catalog resolution (on cache miss) and for `Music.app` to open the album view and trigger playback.
2. **Un-Staged Catalog Tracks Still Require macOS Accessibility Permission:**
   - Apple's `Music.app` AppleScript dictionary (`com.apple.Music.sdef`) has no command to auto-play or playlist-stage un-library catalog URLs (`open location "music://..."` only navigates to the page), `MPMusicPlayerController` / `INPlayMediaIntent` / `SystemMusicPlayer` are `API_UNAVAILABLE(macos)`, and `MusicKit` (`ApplicationMusicPlayer`) requires a paid Apple Developer Program entitlement and plays outside `Music.app`.
   - SpotApple mitigates UI fragility by prioritizing locale-independent `AXIdentifier`s (`trackTable`, `actionButton`, `favoriteBtn`, `secondaryLine`, `play`), multi-container discovery (`AXTable` / `AXList` / `AXScrollArea` / `AXRows`), duration disambiguation, and `AXShowMenu` / `AXConfirm` + recursive submenu expansion fallbacks. Library tracks play via direct `NSAppleScript` without Accessibility, and passing `--keep-staged` (`SPOTAPPLE_KEEP_STAGED=1`) preserves `zzzSpotAppleCache` across restarts so previously staged catalog tracks also bypass Accessibility.
3. **Spotify Web Sync Uses Standard Web APIs First:**
   - Because Spotify does not provide a local IPC playback API for Web Free/Standard playback, SpotApple attaches over localhost CDP using standard W3C `MediaSession` (`metadata`, `playbackState`, `setPositionState`), `HTMLMediaElement`, and `document.title` signals first, with semantic DOM links/sliders only as enrichment—avoiding `window.fetch` interception or network request blocking.
4. **Ad-Hoc Builds vs Persistent Local Signing:**
   - Ad-hoc builds (`codesign -s -` / `--ad-hoc`) pin TCC permissions to a per-build `CDHash`. Using `./scripts/build_app.sh` signs with a persistent local certificate (`SpotApple Local Signing` in your Login Keychain), pinning TCC to `identifier "com.spotapple.app" and certificate leaf = H"..."` so Accessibility & Automation permissions persist across rebuilds.
