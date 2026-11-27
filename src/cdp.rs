use crate::log;
use crate::macos::menubar;
use crate::protocol::SpotifyEvent;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const ADBLOCK_URL_PATTERNS: &[&str] = &[
    "*://*.doubleclick.net/*",
    "*://*.googlesyndication.com/*",
    "*://*.googleadservices.com/*",
    "*://adservice.google.com/*",
    "*://*.moatads.com/*",
    "*://*.scorecardresearch.com/*",
    "*://*.pubmatic.com/*",
    "*://*.rubiconproject.com/*",
    "*://*.openx.net/*",
    "*://*.adnxs.com/*",
    "*://*.criteo.com/*",
    "*://*.outbrain.com/*",
    "*://*.taboola.com/*",
    "*://adeventtracker.spotify.com/*",
    "*://analytics.spotify.com/*",
    "*://log2.spotify.com/*",
    "*://pixel.spotify.com/*",
    "*://spclient.wg.spotify.com/ads/*",
    "*://spclient.wg.spotify.com/ad-logic/*",
    "*://*.spotify.com/ads/*",
    "*://*.spotify.com/ad-logic/*",
    "*://*.spotify.com/gabo-receiver-service/*",
];

const INJECTED_OBSERVER_JS: &str = r#"
(() => {
  const host = (location.hostname || "").toLowerCase();
  const isSpotifyHost = host === "open.spotify.com" || host.endsWith(".spotify.com");
  const allowBlank = __SPOTAPPLE_ALLOW_BLANK__;
  const isBlank = location.href === "about:blank" || location.protocol === "about:";
  if (!isSpotifyHost && !(allowBlank && isBlank)) {
    return;
  }
  if (window.__spotappleInstalled) {
    if (typeof window.__spotappleEmitNow === "function") window.__spotappleEmitNow("reattach");
    return;
  }
  window.__spotappleInstalled = true;

  // Lightweight cosmetic ad-hider (equivalent to uBO element hiding on open.spotify.com)
  try {
    if (!document.getElementById("__spotapple_adblock_css")) {
      const style = document.createElement("style");
      style.id = "__spotapple_adblock_css";
      style.textContent = [
        '[data-testid="ad-slot"]',
        '[data-testid="ad-slot-container"]',
        '[data-testid="billboard-slot"]',
        '[data-testid="hpto-slot"]',
        '[data-testid="leaderboard-ad"]'
      ].join(",") + " { display: none !important; }";
      (document.head || document.documentElement)?.appendChild(style);
    }
  } catch (_) {}

  let activeMediaEl = null;
  let lastTrackKey = "";
  let lastNormTitle = "";
  let lastPlaying = null;
  let lastPosMs = 0;
  let lastSentAt = 0;
  let lastUserInteractAt = 0;
  let lastSeekEmittedMs = -1;
  let lastSeekEmittedAt = 0;
  let pointerSeekActive = false;
  let pendingScrubSeek = false;
  let posAtPointerDownMs = 0;
  let lastClickFracPosMs = -1;
  let scheduled = false;
  let heartbeatTimer = null;
  let observedNode = null;
  let observer = null;
  let mainObserver = null;
  let observedMain = null;
  let prefetchTimer = null;
  let lastHref = location.href;
  const seenPrefetchKeys = new Set();

  function parseTimeStr(s) {
    if (!s) return 0;
    const clean = s.trim();
    if (!clean || clean.startsWith("-")) return 0;
    const parts = clean.split(":").map((n) => parseInt(n, 10));
    if (parts.some((n) => !Number.isFinite(n))) return 0;
    if (parts.length === 2) return (parts[0] * 60 + parts[1]) * 1000;
    if (parts.length === 3) return (parts[0] * 3600 + parts[1] * 60 + parts[2]) * 1000;
    return 0;
  }

  function extractTrackIdFromHref(href) {
    if (!href) return null;
    const trackMatch = href.match(/\/track\/([A-Za-z0-9_-]+)/);
    if (trackMatch) return trackMatch[1];
    const hlMatch = href.match(/spotify:track:([A-Za-z0-9_-]+)/);
    if (hlMatch) return hlMatch[1];
    return null;
  }

  function parseDocumentTitle() {
    const t = (document.title || "").trim();
    if (!t || t.startsWith("Spotify")) return null;
    for (const sep of [" • ", " · ", " - "]) {
      const idx = t.indexOf(sep);
      if (idx > 0) {
        const title = t.slice(0, idx).trim();
        const artist = t.slice(idx + sep.length).trim();
        if (title && artist && !artist.startsWith("Spotify")) {
          return { title, artist };
        }
      }
    }
    return null;
  }

  function pushPrefetchItems(candidates) {
    if (!candidates || !candidates.length) return;
    const batch = [];
    for (const item of candidates) {
      if (!item || !item.title) continue;
      const dedupKey =
        item.trackId || `${item.title.toLowerCase()}|${(item.artist || "").toLowerCase()}`;
      if (seenPrefetchKeys.has(dedupKey)) continue;
      seenPrefetchKeys.add(dedupKey);
      if (seenPrefetchKeys.size > 2000) {
        seenPrefetchKeys.clear();
      }
      batch.push(item);
      if (batch.length >= 24) break;
    }
    if (batch.length > 0 && typeof window.__spotapple_push === "function") {
      try {
        window.__spotapple_push(
          JSON.stringify({
            kind: "prefetch",
            prefetch: batch
          })
        );
      } catch (_) {}
    }
  }

  function extractTracksFromApiJson(root) {
    const found = [];
    const stack = [root];
    let visited = 0;
    while (stack.length > 0 && visited < 2200 && found.length < 32) {
      const cur = stack.pop();
      visited += 1;
      if (!cur || typeof cur !== "object") continue;
      if (Array.isArray(cur)) {
        for (let i = cur.length - 1; i >= 0; i--) {
          stack.push(cur[i]);
        }
        continue;
      }

      if (
        typeof cur.uri === "string" &&
        cur.uri.startsWith("spotify:track:") &&
        typeof cur.name === "string" &&
        cur.name.trim()
      ) {
        const trackId = cur.uri.slice("spotify:track:".length);
        const artistItems = cur.artists?.items || cur.firstArtist?.items || [];
        const artist = Array.isArray(artistItems)
          ? artistItems
              .map((a) => a?.profile?.name || a?.name)
              .filter(Boolean)
              .join(", ")
          : "";
        const album = cur.albumOfTrack?.name || cur.album?.name || null;
        const durationMs =
          cur.duration?.totalMilliseconds || cur.trackDuration?.totalMilliseconds || 0;
        found.push({
          trackId,
          title: cur.name.trim(),
          artist,
          album,
          durationMs: Number.isFinite(durationMs) ? durationMs : 0
        });
      } else if (
        cur.type === "track" &&
        typeof cur.id === "string" &&
        typeof cur.name === "string" &&
        cur.name.trim()
      ) {
        const artist = Array.isArray(cur.artists)
          ? cur.artists.map((a) => a?.name).filter(Boolean).join(", ")
          : "";
        found.push({
          trackId: cur.id,
          title: cur.name.trim(),
          artist,
          album: cur.album?.name || null,
          durationMs: Number.isFinite(cur.duration_ms) ? cur.duration_ms : 0
        });
      }

      for (const k of Object.keys(cur)) {
        const v = cur[k];
        if (v && typeof v === "object") stack.push(v);
      }
    }
    if (found.length > 0) {
      pushPrefetchItems(found);
    }
  }

  // Intercept Spotify Web Search / Playlist / Album Pathfinder JSON responses
  // so tracks resolve in parallel before React finishes rendering DOM rows.
  try {
    const origFetch = window.fetch;
    if (typeof origFetch === "function") {
      window.fetch = function (...args) {
        const p = origFetch.apply(this, args);
        try {
          const url = typeof args[0] === "string" ? args[0] : (args[0]?.url || "");
          if (
            url.includes("pathfinder/v2/query") ||
            url.includes("spclient.wg.spotify.com/") ||
            url.includes("/v1/search")
          ) {
            p.then((res) => {
              if (res && res.ok) {
                return res.clone().json().then((json) => extractTracksFromApiJson(json));
              }
            }).catch(() => {});
          }
        } catch (_) {}
        return p;
      };
    }
  } catch (_) {}

  function extractTrackFromRow(container) {
    const trackLink = container.querySelector('a[href*="/track/"], [data-testid="internal-track-link"]');
    const col2 = container.querySelector('[aria-colindex="2"]');
    const titleEl =
      trackLink ||
      col2?.querySelector('[data-encore-id="text"][dir="auto"]') ||
      col2?.querySelector('div[dir="auto"]');
    const title = titleEl?.textContent?.trim() || "";
    if (!title) return null;

    const trackId = extractTrackIdFromHref(trackLink?.getAttribute("href") || "");
    const artistLinks = Array.from(container.querySelectorAll('a[href*="/artist/"]'));
    let artist = artistLinks
      .map((a) => a.textContent?.trim())
      .filter(Boolean)
      .join(", ");

    if (!artist) {
      const playLabel = container
        .querySelector('[aria-colindex="1"] button[aria-label]')
        ?.getAttribute("aria-label") || "";
      const byIdx = playLabel.lastIndexOf(" by ");
      if (playLabel.startsWith("Play ") && byIdx > 5) {
        artist = playLabel.slice(byIdx + 4).trim();
      }
    }

    const album =
      container
        .querySelector('[aria-colindex="3"] a[href*="/album/"]')
        ?.textContent?.trim() || null;

    let durationMs = 0;
    const rowText = container.textContent || "";
    const durMatch = rowText.match(/(\d+:\d{2})(?:\s|$)/);
    if (durMatch) {
      durationMs = parseTimeStr(durMatch[1]);
    }
    return { trackId, title, artist, album, durationMs };
  }

  function findRowContainerForLink(trackLink) {
    let p = trackLink.parentElement;
    for (let i = 0; i < 6 && p; i++) {
      if (
        p.querySelectorAll('a[href*="/artist/"]').length > 0 &&
        p.querySelectorAll('a[href*="/track/"]').length === 1
      ) {
        return p;
      }
      p = p.parentElement;
    }
    return trackLink.closest('[data-testid="tracklist-row"], [role="row"]') || trackLink.parentElement;
  }

  function collectAndSendPrefetch() {
    try {
      const visibleEntries = [];
      const offscreenEntries = [];
      const vh = window.innerHeight || 900;

      const classifyAndPush = (el, item) => {
        if (!item) return;
        const rect = el.getBoundingClientRect ? el.getBoundingClientRect() : null;
        if (rect && rect.height > 0 && rect.bottom >= 0 && rect.top <= vh + 220) {
          visibleEntries.push(item);
        } else {
          offscreenEntries.push(item);
        }
      };

      const structuredRows = document.querySelectorAll(
        '[data-testid="tracklist-row"], [role="row"]'
      );
      for (const row of structuredRows) {
        classifyAndPush(row, extractTrackFromRow(row));
        if (visibleEntries.length + offscreenEntries.length >= 30) break;
      }

      if (visibleEntries.length + offscreenEntries.length < 30) {
        const links = document.querySelectorAll('main a[href*="/track/"]');
        for (const link of links) {
          if (link.closest('[data-testid="now-playing-widget"]')) continue;
          const container = findRowContainerForLink(link);
          if (container) {
            classifyAndPush(container, extractTrackFromRow(container));
          }
          if (visibleEntries.length + offscreenEntries.length >= 30) break;
        }
      }

      const ordered = visibleEntries.concat(offscreenEntries).slice(0, 24);
      pushPrefetchItems(ordered);
    } catch (_) {}
  }

  function schedulePrefetch(delayMs = 100) {
    if (prefetchTimer) clearTimeout(prefetchTimer);
    prefetchTimer = setTimeout(() => {
      prefetchTimer = null;
      collectAndSendPrefetch();
    }, delayMs);
  }

  function readTimelineMs() {
    const slider =
      document.querySelector('[data-testid="playback-progressbar"] input[type="range"]') ||
      document.querySelector('[data-testid="progress-bar"] input[type="range"]') ||
      document.querySelector('[data-testid="playback-progressbar"] [role="slider"]');
    const progressBar = document.querySelector('[data-testid="progress-bar"]');

    let durationMs = 0;
    let sliderPosMs = -1;

    if (slider) {
      const maxRaw = parseFloat(slider.getAttribute("max") || slider.getAttribute("aria-valuemax") || "0");
      const valRaw = parseFloat(slider.value ?? slider.getAttribute("aria-valuenow") ?? "0");
      if (Number.isFinite(maxRaw) && maxRaw > 0) {
        const scale = maxRaw > 10000 ? 1 : 1000;
        durationMs = Math.round(maxRaw * scale);
        if (Number.isFinite(valRaw) && valRaw >= 0) {
          sliderPosMs = Math.round(valRaw * scale);
        }
      }
    }

    if (durationMs === 0) {
      durationMs = parseTimeStr(document.querySelector('[data-testid="playback-duration"]')?.textContent);
    }
    if (
      durationMs === 0 &&
      activeMediaEl &&
      Number.isFinite(activeMediaEl.duration) &&
      activeMediaEl.duration > 5
    ) {
      durationMs = Math.round(activeMediaEl.duration * 1000);
    }

    // Prefer exact CSS --progress-bar-transform percentage over quantized 5s range steps
    let barPosMs = -1;
    if (progressBar && durationMs > 0) {
      const rawPct = progressBar.style?.getPropertyValue("--progress-bar-transform") || "";
      const pct = parseFloat(rawPct);
      if (Number.isFinite(pct) && pct >= 0 && pct <= 100) {
        barPosMs = Math.round((pct / 100) * durationMs);
      }
    }

    const domTextPosMs = parseTimeStr(
      document.querySelector('[data-testid="playback-position"]')?.textContent
    );

    let positionMs = 0;
    if (barPosMs >= 0) {
      positionMs = barPosMs;
    } else if (sliderPosMs >= 0) {
      positionMs = sliderPosMs;
    } else if (domTextPosMs > 0) {
      positionMs = domTextPosMs;
    } else if (activeMediaEl && Number.isFinite(activeMediaEl.currentTime)) {
      positionMs = Math.round(activeMediaEl.currentTime * 1000);
    }

    if (durationMs > 0 && positionMs > durationMs) {
      positionMs = durationMs;
    }
    return { durationMs, positionMs };
  }

  function readState(reason) {
    const widget = document.querySelector('[data-testid="now-playing-widget"]');
    const titleEl =
      document.querySelector('[data-testid="context-item-info-title"] a') ||
      document.querySelector('[data-testid="context-item-link"]') ||
      document.querySelector('[data-testid="context-item-info-title"]');
    const artistLinks = Array.from(
      document.querySelectorAll('[data-testid="context-item-info-subtitles"] a')
    );

    const domTitle = titleEl?.textContent?.trim() || "";
    const domArtist = artistLinks.map((a) => a.textContent?.trim()).filter(Boolean).join(", ");
    const msMeta = navigator.mediaSession?.metadata;
    const msTitle = msMeta?.title?.trim() || "";
    const msArtist = msMeta?.artist?.trim() || "";
    const msAlbum = msMeta?.album?.trim() || null;
    const docFallback = parseDocumentTitle();

    const playBtn = document.querySelector('[data-testid="control-button-playpause"]');
    const playLabel = (playBtn?.getAttribute("aria-label") || "").toLowerCase();
    const adNode =
      document.querySelector('[data-testid="ad-slot"]') ||
      document.querySelector('[data-testid="context-item-info-ad-title"]');
    const widgetLabel = (widget?.getAttribute("aria-label") || "").toLowerCase();

    const title = domTitle || msTitle || docFallback?.title || "";
    const artist = domArtist || msArtist || docFallback?.artist || "";
    const isAd =
      Boolean(adNode) ||
      widgetLabel.includes("advertisement") ||
      (document.title || "").toLowerCase().includes("advertisement") ||
      (title.toLowerCase() === "advertisement" && !artist) ||
      (title.toLowerCase() === "spotify" && !artist);

    let isPlaying = false;
    if (playLabel.includes("pause")) {
      isPlaying = true;
    } else if (playLabel.includes("play")) {
      isPlaying = false;
    } else if (navigator.mediaSession?.playbackState === "playing") {
      isPlaying = true;
    } else if (navigator.mediaSession?.playbackState === "paused") {
      isPlaying = false;
    } else if (activeMediaEl) {
      isPlaying = !activeMediaEl.paused;
    }

    let { durationMs, positionMs } = readTimelineMs();

    if (!title && !isAd) return;

    const trackId = extractTrackIdFromHref(titleEl?.getAttribute("href") || "");
    const normTitle = title.toLowerCase().replace(/\s+/g, " ").trim();
    const trackKey = trackId ? `id:${trackId}` : `t:${normTitle}|${artist.toLowerCase().trim()}`;

    const nowMs = Date.now();
    const sameId =
      trackKey === lastTrackKey ||
      !trackId ||
      !lastTrackKey.startsWith("id:");
    const isSameTrack =
      lastNormTitle !== "" && normTitle === lastNormTitle && sameId;

    // Strict user-initiated seek only: never emit seek from non-user <audio>.seeked buffering/EOS.
    const recentUserSeek = nowMs - lastUserInteractAt < 1800;

    if (reason === "slider_seek" && recentUserSeek && lastClickFracPosMs >= 0) {
      // If UI scrubber hasn't visually updated from the pre-click position yet, use pointer fraction
      if (Math.abs(positionMs - posAtPointerDownMs) < 900 && Math.abs(lastClickFracPosMs - posAtPointerDownMs) > 1400) {
        positionMs = lastClickFracPosMs;
      }
      lastClickFracPosMs = -1;
    }

    let kind = "heartbeat";
    if (!isSameTrack) {
      kind = "track_change";
      lastTrackKey = trackKey;
      lastNormTitle = normTitle;
      lastSeekEmittedMs = -1;
    } else if (lastPlaying !== null && isPlaying !== lastPlaying) {
      kind = isPlaying ? "play" : "pause";
    } else if (
      (reason === "slider_seek" || (reason === "seeked" && pendingScrubSeek)) &&
      recentUserSeek
    ) {
      const nearEndTransition = durationMs > 8000 && positionMs > durationMs - 2500;
      const unchangedFromPointerDown =
        reason === "slider_seek" &&
        posAtPointerDownMs > 0 &&
        Math.abs(positionMs - posAtPointerDownMs) < 1000;
      const duplicateTarget =
        lastSeekEmittedMs >= 0 &&
        nowMs - lastSeekEmittedAt < 1500 &&
        Math.abs(positionMs - lastSeekEmittedMs) < 1800;
      if (nearEndTransition || unchangedFromPointerDown || duplicateTarget) {
        if (reason === "slider_seek") pendingScrubSeek = false;
        return;
      }
      kind = "seek";
      pendingScrubSeek = false;
      lastSeekEmittedMs = positionMs;
      lastSeekEmittedAt = nowMs;
    }

    if (kind === "heartbeat") {
      if (!isPlaying && reason !== "init" && reason !== "reattach") {
        return;
      }
      if (lastSentAt > 0 && nowMs - lastSentAt < 5000 && reason !== "init" && reason !== "reattach") {
        return;
      }
    }

    lastPlaying = isPlaying;
    lastPosMs = positionMs;
    lastSentAt = nowMs;

    const payload = {
      kind,
      trackId,
      title,
      artist,
      album: msAlbum,
      durationMs,
      positionMs,
      isPlaying,
      isAd
    };

    try {
      if (typeof window.__spotapple_push === "function") {
        window.__spotapple_push(JSON.stringify(payload));
      }
    } catch (_) {}

    if (kind === "track_change") {
      schedulePrefetch(100);
    }

    if (isPlaying && !heartbeatTimer) {
      heartbeatTimer = setInterval(() => readState("heartbeat"), 5000);
    } else if (!isPlaying && heartbeatTimer) {
      clearInterval(heartbeatTimer);
      heartbeatTimer = null;
    }
  }

  window.__spotappleEmitNow = readState;

  function scheduleRead(reason) {
    if (scheduled && reason === "mutation") return;
    scheduled = true;
    queueMicrotask(() => {
      scheduled = false;
      readState(reason);
    });
  }

  function attachMedia(el) {
    if (!el || el.__spotappleHooked) return;
    el.__spotappleHooked = true;
    activeMediaEl = el;
    for (const evt of ["play", "pause", "seeked", "loadedmetadata", "durationchange"]) {
      el.addEventListener(evt, () => {
        activeMediaEl = el;
        scheduleRead(evt);
      });
    }
  }

  for (const evt of ["play", "pause", "seeked", "timeupdate"]) {
    document.addEventListener(
      evt,
      (e) => {
        if (e.target instanceof HTMLMediaElement) {
          const wasNew = !e.target.__spotappleHooked;
          attachMedia(e.target);
          if (evt !== "timeupdate" || wasNew) {
            scheduleRead(evt);
          }
        }
      },
      true
    );
  }

  // Track pointer drags that start on the progress bar even if pointerup lands outside it
  document.addEventListener(
    "pointerup",
    (e) => {
      if (!pointerSeekActive) return;
      pointerSeekActive = false;
      pendingScrubSeek = true;
      lastUserInteractAt = Date.now();
      const bar =
        document.querySelector('[data-testid="progress-bar"]') ||
        document.querySelector('[data-testid="playback-progressbar"]');
      if (bar) {
        const rect = bar.getBoundingClientRect();
        const { durationMs } = readTimelineMs();
        if (rect.width > 10 && durationMs > 0) {
          const frac = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
          lastClickFracPosMs = Math.round(frac * durationMs);
        }
      }
      setTimeout(() => scheduleRead("slider_seek"), 150);
    },
    true
  );

  const origPlay = HTMLMediaElement.prototype.play;
  HTMLMediaElement.prototype.play = function (...args) {
    attachMedia(this);
    const res = origPlay.apply(this, args);
    scheduleRead("play_call");
    return res;
  };

  const origPause = HTMLMediaElement.prototype.pause;
  HTMLMediaElement.prototype.pause = function (...args) {
    attachMedia(this);
    const res = origPause.apply(this, args);
    scheduleRead("pause_call");
    return res;
  };

  try {
    const msProto = window.MediaSession && window.MediaSession.prototype;
    if (msProto) {
      for (const prop of ["metadata", "playbackState"]) {
        const desc = Object.getOwnPropertyDescriptor(msProto, prop);
        if (desc && desc.set) {
          Object.defineProperty(msProto, prop, {
            configurable: true,
            enumerable: desc.enumerable,
            get: desc.get,
            set(val) {
              desc.set.call(this, val);
              scheduleRead("mediasession_" + prop);
            }
          });
        }
      }
    }
  } catch (_) {}

  function ensureObserver() {
    for (const el of document.querySelectorAll("audio, video")) {
      attachMedia(el);
    }

    if (location.href !== lastHref) {
      lastHref = location.href;
      schedulePrefetch(100);
    }

    const mainNode = document.querySelector("main") || document.body;
    if (mainNode && mainNode !== observedMain) {
      if (mainObserver) mainObserver.disconnect();
      observedMain = mainNode;
      mainObserver = new MutationObserver(() => schedulePrefetch(120));
      mainObserver.observe(mainNode, { childList: true, subtree: true });
      schedulePrefetch(120);
    }

    const target =
      document.querySelector('[data-testid="now-playing-bar"]') ||
      document.querySelector('[data-testid="now-playing-widget"]') ||
      document.querySelector("footer");

    if (target && target !== observedNode) {
      if (observer) observer.disconnect();
      observedNode = target;
      observer = new MutationObserver(() => scheduleRead("mutation"));
      observer.observe(target, {
        subtree: true,
        childList: true,
        characterData: true,
        attributes: true,
        attributeFilter: ["aria-label", "href"]
      });
      const bar =
        target.querySelector('[data-testid="playback-progressbar"]') ||
        target.querySelector('[data-testid="progress-bar"]') ||
        target;
      if (!bar.__spotappleBarHooked) {
        bar.__spotappleBarHooked = true;
        bar.addEventListener(
          "pointerdown",
          () => {
            pointerSeekActive = true;
            posAtPointerDownMs = readTimelineMs().positionMs;
            lastClickFracPosMs = -1;
            lastUserInteractAt = Date.now();
          },
          true
        );
        bar.addEventListener(
          "keydown",
          (e) => {
            if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
              posAtPointerDownMs = readTimelineMs().positionMs;
              lastClickFracPosMs = -1;
              pendingScrubSeek = true;
              lastUserInteractAt = Date.now();
              setTimeout(() => scheduleRead("slider_seek"), 140);
            }
          },
          true
        );
      }
      readState("init");
    }
  }

  ensureObserver();
  setInterval(ensureObserver, 750);
})();
"#;

#[derive(Debug, Deserialize)]
struct CdpTarget {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CdpVersion {
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

pub enum BrowserCommand {
    BringToFront,
    Shutdown,
}

pub struct BrowserHandle {
    pub port: u16,
    pub browser_bin: PathBuf,
    pub profile_dir: PathBuf,
    pub child: Option<Child>,
}

impl BrowserHandle {
    fn activate_browser_window(&self) {
        if let Some(pid) = self.child.as_ref().and_then(|c| c.id()) {
            menubar::activate_pid(pid);
        } else if let Some(app_bundle) = self
            .browser_bin
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            let _ = std::process::Command::new("open")
                .arg("-a")
                .arg(app_bundle)
                .spawn();
        }
    }

    pub async fn bring_to_front_or_reopen(&self, http: &reqwest::Client) {
        let targets = fetch_targets(http, self.port).await.unwrap_or_default();
        if let Some(target) = pick_spotify_target(&targets) {
            if let Some(ref ws_url) = target.ws_url {
                if let Ok((mut ws, _)) = connect_async(ws_url).await {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": 1, "method": "Page.bringToFront"}).to_string().into(),
                        ))
                        .await;
                    let _ = ws.close(None).await;
                }
            }
            self.activate_browser_window();
        } else {
            let _ = Command::new(&self.browser_bin)
                .arg("--app=https://open.spotify.com")
                .arg(format!("--user-data-dir={}", self.profile_dir.display()))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            self.activate_browser_window();
        }
    }

    pub async fn shutdown(&mut self, http: &reqwest::Client) {
        if let Ok(resp) = http
            .get(format!("http://127.0.0.1:{}/json/version", self.port))
            .send()
            .await
        {
            if let Ok(ver) = resp.json::<CdpVersion>().await {
                if let Some(ws_url) = ver.ws_url {
                    if let Ok((mut ws, _)) = connect_async(&ws_url).await {
                        let _ = ws
                            .send(Message::Text(
                                json!({"id": 1, "method": "Browser.close"}).to_string().into(),
                            ))
                            .await;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let _ = ws.close(None).await;
                    }
                }
            }
        }
        if let Some(ref mut child) = self.child {
            let _ = child.kill().await;
        }
    }
}

pub fn find_chromium_binary() -> Result<PathBuf, String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();

    let candidates = [
        PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        home.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        home.join("Desktop/Google Chrome.app/Contents/MacOS/Google Chrome"),
        PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
    ];

    for p in candidates {
        if p.is_file() {
            return Ok(p);
        }
    }

    for (bundle_id, bin_name) in [
        ("com.google.Chrome", "Google Chrome"),
        ("com.microsoft.edgemac", "Microsoft Edge"),
    ] {
        if let Ok(out) = std::process::Command::new("mdfind")
            .arg(format!("kMDItemCFBundleIdentifier == '{bundle_id}'"))
            .output()
        {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let candidate = Path::new(line.trim())
                        .join("Contents/MacOS")
                        .join(bin_name);
                    if candidate.is_file() {
                        return Ok(candidate);
                    }
                }
            }
        }
    }

    Err("Could not find Google Chrome (needed for Spotify Web Widevine DRM)".to_string())
}

fn pick_free_port() -> Result<u16, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Failed to bind free port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed to read local_addr: {e}"))?
        .port();
    Ok(port)
}

async fn fetch_targets(http: &reqwest::Client, port: u16) -> Option<Vec<CdpTarget>> {
    let resp = http
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Vec<CdpTarget>>().await.ok()
}

fn pick_spotify_target(targets: &[CdpTarget]) -> Option<&CdpTarget> {
    targets
        .iter()
        .find(|t| t.kind == "page" && t.url.contains("open.spotify.com"))
        .or_else(|| targets.iter().find(|t| t.kind == "page"))
}

pub async fn launch_isolated_spotify_app(
    profile_dir: PathBuf,
    headless_probe: bool,
) -> Result<BrowserHandle, String> {
    let browser_bin = find_chromium_binary()?;
    let _ = fs::create_dir_all(&profile_dir);

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| e.to_string())?;

    let port_file = profile_dir.join("DevToolsActivePort");
    if !headless_probe {
        if let Ok(contents) = fs::read_to_string(&port_file) {
            if let Some(existing_port) = contents
                .lines()
                .next()
                .and_then(|l| l.trim().parse::<u16>().ok())
            {
                if fetch_targets(&http, existing_port).await.is_some() {
                    let handle = BrowserHandle {
                        port: existing_port,
                        browser_bin,
                        profile_dir,
                        child: None,
                    };
                    handle.bring_to_front_or_reopen(&http).await;
                    return Ok(handle);
                }
            }
        }
    }

    let port = pick_free_port()?;
    let mut cmd = Command::new(&browser_bin);
    if headless_probe {
        cmd.arg("--headless=new").arg("about:blank");
    } else {
        cmd.arg("--app=https://open.spotify.com");
    }
    cmd.arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--mute-audio")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-timer-throttling")
        .arg("--disable-renderer-backgrounding")
        .arg("--window-size=1180,820")
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch Chrome Spotify window: {e}"))?;

    for _ in 0..80 {
        if fetch_targets(&http, port).await.is_some() {
            return Ok(BrowserHandle {
                port,
                browser_bin,
                profile_dir,
                child: Some(child),
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Err("Timed out waiting for Spotify Chrome window CDP endpoint".to_string())
}

fn render_observer_js(allow_blank: bool) -> String {
    INJECTED_OBSERVER_JS.replace(
        "__SPOTAPPLE_ALLOW_BLANK__",
        if allow_blank { "true" } else { "false" },
    )
}

pub async fn run_cdp_loop(
    mut handle: BrowserHandle,
    event_tx: UnboundedSender<SpotifyEvent>,
    mut cmd_rx: UnboundedReceiver<BrowserCommand>,
    status_cb: impl Fn(&str) + Send + Sync + 'static,
    verbose: bool,
    allow_blank_origin: bool,
) {
    let observer_js = render_observer_js(allow_blank_origin);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("reqwest client init");
    let mut first_attach = true;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BrowserCommand::BringToFront => handle.bring_to_front_or_reopen(&http).await,
                BrowserCommand::Shutdown => {
                    handle.shutdown(&http).await;
                    return;
                }
            }
        }

        let Some(targets) = fetch_targets(&http, handle.port).await else {
            let child_exited = handle
                .child
                .as_mut()
                .map_or(true, |c| matches!(c.try_wait(), Ok(Some(_))));
            if child_exited {
                log::verbose("[CDP] Spotify Chrome exited; stopping SpotApple.");
                return;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        };

        let Some(target) = pick_spotify_target(&targets) else {
            let child_exited = handle
                .child
                .as_mut()
                .map_or(true, |c| matches!(c.try_wait(), Ok(Some(_))));
            if child_exited {
                return;
            }
            status_cb("Spotify window closed — click Show Spotify Window");
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        BrowserCommand::BringToFront => handle.bring_to_front_or_reopen(&http).await,
                        BrowserCommand::Shutdown => {
                            handle.shutdown(&http).await;
                            return;
                        }
                    }
                    continue;
                }
            }
        };

        let Some(ref ws_url) = target.ws_url else {
            tokio::time::sleep(Duration::from_millis(400)).await;
            continue;
        };

        if verbose {
            log::verbose(&format!("[CDP] Attaching to target: {} ({})", target.url, ws_url));
        }

        let Ok((ws_stream, _)) = connect_async(ws_url).await else {
            tokio::time::sleep(Duration::from_millis(400)).await;
            continue;
        };

        let (mut write, mut read) = ws_stream.split();
        let mut next_id: u64 = 1;

        let setup_msgs = [
            json!({"id": next_id, "method": "Runtime.enable"}),
            json!({"id": next_id + 1, "method": "Page.enable"}),
            json!({"id": next_id + 2, "method": "Network.enable"}),
            json!({
                "id": next_id + 3,
                "method": "Network.setBlockedURLs",
                "params": {"urls": ADBLOCK_URL_PATTERNS}
            }),
            json!({
                "id": next_id + 4,
                "method": "Runtime.addBinding",
                "params": {"name": "__spotapple_push"}
            }),
            json!({
                "id": next_id + 5,
                "method": "Page.addScriptToEvaluateOnNewDocument",
                "params": {"source": observer_js}
            }),
            json!({
                "id": next_id + 6,
                "method": "Runtime.evaluate",
                "params": {"expression": observer_js}
            }),
        ];
        next_id += 7;

        let mut setup_ok = true;
        for m in setup_msgs {
            if write.send(Message::Text(m.to_string().into())).await.is_err() {
                setup_ok = false;
                break;
            }
        }
        if !setup_ok {
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }

        if first_attach {
            first_attach = false;
            handle.activate_browser_window();
            log::info(&format!(
                "[INIT] Chrome CDP attached ({} ad/tracker URL rules active)",
                ADBLOCK_URL_PATTERNS.len()
            ));
        }
        status_cb("Connected — play any song in Spotify");

        loop {
            tokio::select! {
                msg_opt = read.next() => {
                    let Some(msg_res) = msg_opt else {
                        break;
                    };
                    let Ok(msg) = msg_res else {
                        break;
                    };
                    match msg {
                        Message::Text(txt) => {
                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                if let Some(method) = val.get("method").and_then(|m| m.as_str()) {
                                    if method == "Runtime.bindingCalled" {
                                        let name = val.pointer("/params/name").and_then(|v| v.as_str());
                                        let payload = val.pointer("/params/payload").and_then(|v| v.as_str());
                                        if name == Some("__spotapple_push") {
                                            if let Some(raw) = payload {
                                                if let Ok(ev) = serde_json::from_str::<SpotifyEvent>(raw) {
                                                    let _ = event_tx.send(ev);
                                                }
                                            }
                                        }
                                    } else if method == "Runtime.executionContextCreated" {
                                        let rebind = json!({
                                            "id": next_id,
                                            "method": "Runtime.addBinding",
                                            "params": {"name": "__spotapple_push"}
                                        });
                                        let reinject = json!({
                                            "id": next_id + 1,
                                            "method": "Runtime.evaluate",
                                            "params": {"expression": observer_js}
                                        });
                                        next_id += 2;
                                        let _ = write.send(Message::Text(rebind.to_string().into())).await;
                                        let _ = write.send(Message::Text(reinject.to_string().into())).await;
                                    }
                                }
                            }
                        }
                        Message::Ping(p) => {
                            let _ = write.send(Message::Pong(p)).await;
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        Some(BrowserCommand::BringToFront) => {
                            let bring = json!({"id": next_id, "method": "Page.bringToFront"});
                            next_id += 1;
                            let _ = write.send(Message::Text(bring.to_string().into())).await;
                            handle.activate_browser_window();
                        }
                        Some(BrowserCommand::Shutdown) | None => {
                            let _ = write.close().await;
                            handle.shutdown(&http).await;
                            return;
                        }
                    }
                }
            }
        }

        log::verbose("[CDP] Target disconnected (re-attaching)...");
        tokio::time::sleep(Duration::from_millis(350)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_observer_origin_in_production_mode() {
        let prod_js = render_observer_js(false);
        assert!(prod_js.contains("const allowBlank = false;"));
        assert!(!prod_js.contains("__SPOTAPPLE_ALLOW_BLANK__"));
        let probe_js = render_observer_js(true);
        assert!(probe_js.contains("const allowBlank = true;"));
    }
}
