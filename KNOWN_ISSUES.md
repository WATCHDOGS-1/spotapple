# Known Issues

## Physical / OS Boundaries (`alpha5.0`)

1. **`< 1 ms` Total Latency Is Physically Impossible Over Apple Events & HLS Streaming:**
   - Pre-staged `zzzSpotAppleCache` tracks and local Apple Music library tracks trigger `Music.app` playback in `~8–35ms` of AppleScript IPC, after which Apple `Music.app` takes its own network/codec startup time to decode lossless audio.
   - An un-staged catalog song clicked immediately before background staging completes still requires `~2–5s` for remote catalog resolution (on cache miss) and for `Music.app` to open the album view and trigger playback.
2. **Un-Staged Catalog Tracks Still Require macOS Accessibility Permission:**
   - Apple's `Music.app` AppleScript dictionary (`com.apple.Music.sdef`) has no command to auto-play or playlist-stage un-library catalog URLs (`open location "music://..."` only navigates to the page), `MPMusicPlayerController` / `INPlayMediaIntent` / `SystemMusicPlayer` are `API_UNAVAILABLE(macos)`, and `MusicKit` (`ApplicationMusicPlayer`) requires a paid Apple Developer Program entitlement and plays outside `Music.app`.
   - SpotApple mitigates UI fragility by prioritizing locale-independent `AXIdentifier`s (`trackTable`, `actionButton`, `favoriteBtn`, `secondaryLine`, `play`), multi-container discovery (`AXTable` / `AXList` / `AXRows`), duration disambiguation, and `AXShowMenu` + recursive submenu expansion fallbacks, while playing library and pre-staged tracks via direct `NSAppleScript` without Accessibility UI clicks.
3. **Ad-Hoc Builds vs Persistent Local Signing:**
   - Ad-hoc builds (`codesign -s -` / `--ad-hoc`) pin TCC permissions to a per-build `CDHash`. Using `./scripts/build_app.sh` signs with a persistent local certificate (`SpotApple Local Signing` in your Login Keychain), pinning TCC to `identifier "com.spotapple.app" and certificate leaf = H"..."` so Accessibility & Automation permissions persist across rebuilds.
