# Known Issues

## Physical / OS Boundaries (`alpha4.0`)

1. **`< 1 ms` Total Latency Is Physically Impossible Over Apple Events & HLS Streaming:**
   - Pre-staged `zzzSpotAppleCache` tracks and local Apple Music library tracks trigger `Music.app` playback in `~8–35ms` of AppleScript IPC, after which Apple `Music.app` takes its own network/codec startup time to decode lossless audio.
   - An un-staged catalog song clicked immediately before background staging completes still requires `~2–5s` for remote catalog resolution (on cache miss) and for `Music.app` to open the album view and trigger playback.
2. **Ad-Hoc Rebuilds Require One-Time `-` / `+` Re-Grant in Accessibility:**
   - Without a paid Apple Developer ID certificate, `/Applications/SpotApple.app` is ad-hoc signed (`codesign -s -`), pinning TCC Accessibility to its binary `CDHash`. When updating builds, remove (`−`) the older entry in **System Settings → Privacy & Security → Accessibility** and click (`+`) to add `/Applications/SpotApple.app`.
