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

const INJECTED_OBSERVER_JS: &str = r#"
(() => {
  const host = (location.hostname || "").toLowerCase();
  const isSpotifyHost = host === "open.spotify.com" || host.endsWith(".spotify.com");
  const allowBlank = __SPOTAPPLE_ALLOW_BLANK__;
  const experimentalPrefetch = __SPOTAPPLE_EXPERIMENTAL_PREFETCH__;
  const isBlank = location.href === "about:blank" || location.protocol === "about:";
  if (!isSpotifyHost && !(allowBlank && isBlank)) {
    return;
  }
  if (window.__spotappleInstalled) {
    if (typeof window.__spotappleEmitNow === "function") window.__spotappleEmitNow("reattach");
    return;
  }
  window.__spotappleInstalled = true;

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
  let titleObserver = null;
  let mainObserver = null;
  let observedMain = null;
  let prefetchTimer = null;
  let lastHref = location.href;
  let msPosState = null; // { durationMs, positionMs, playbackRate, updatedAtMs }
  let currentTrackSnapshot = { trackId: null, normTitle: "", normArtist: "" };
  let queueEpoch = 0;
  let lastWindowSig = "";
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

  function pushPrefetchItems(candidates, epoch, forceEmit = false) {
    if (!candidates || !candidates.length) return;
    const batch = [];
    for (const item of candidates) {
      if (!item || !item.title) continue;
      const dedupKey =
        item.trackId || `${item.title.toLowerCase()}|${(item.artist || "").toLowerCase()}`;
      if (!experimentalPrefetch && !forceEmit) {
        if (seenPrefetchKeys.has(dedupKey)) continue;
        seenPrefetchKeys.add(dedupKey);
        if (seenPrefetchKeys.size > 2000) {
          seenPrefetchKeys.clear();
        }
      }
      batch.push(item);
      if (batch.length >= 15) break;
    }
    if (batch.length > 0 && typeof window.__spotapple_push === "function") {
      try {
        window.__spotapple_push(
          JSON.stringify({
            kind: "prefetch",
            queueEpoch: epoch,
            prefetch: batch
          })
        );
      } catch (_) {}
    }
  }

  function extractTrackFromRow(container) {
    const trackLink = container.querySelector('a[href*="/track/"], [data-testid="internal-track-link"]');
    const col2 = container.querySelector('[aria-colindex="2"]');
    const titleEl =
      trackLink ||
      col2?.querySelector('[data-encore-id="text"][dir="auto"]') ||
      col2?.querySelector('div[dir="auto"], span[dir="auto"]');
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
        .querySelector('[aria-colindex="1"] button[aria-label], button[aria-label^="Play "]')
        ?.getAttribute("aria-label") || "";
      const byIdx = playLabel.lastIndexOf(" by ");
      if (playLabel.startsWith("Play ") && byIdx > 5) {
        artist = playLabel.slice(byIdx + 4).trim();
      }
    }

    const album =
      container
        .querySelector('a[href*="/album/"]')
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

  function normSimple(s) {
    return (s || "").toLowerCase().replace(/\s+/g, " ").trim();
  }

  function rowMatchesCurrent(row, item) {
    if (!item) return false;
    if (currentTrackSnapshot.trackId && item.trackId && item.trackId === currentTrackSnapshot.trackId) {
      return true;
    }
    const pauseBtn = row?.querySelector?.('button[aria-label^="Pause "]');
    if (pauseBtn) return true;
    if (!currentTrackSnapshot.normTitle) return false;
    const rt = normSimple(item.title);
    if (rt !== currentTrackSnapshot.normTitle) return false;
    if (!currentTrackSnapshot.normArtist) return true;
    const ra = normSimple(item.artist);
    return !ra || ra.includes(currentTrackSnapshot.normArtist) || currentTrackSnapshot.normArtist.includes(ra);
  }

  function collectQueuePanelTracks() {
    const queueRoot =
      document.querySelector('[data-testid="queue-panel"]') ||
      document.querySelector('aside[aria-label*="Queue"]') ||
      document.querySelector('section[aria-label*="Queue"]') ||
      (location.pathname.startsWith("/queue") ? document.querySelector("main") : null);
    if (!queueRoot) return [];

    const out = [];
    const seen = new Set();
    const rows = queueRoot.querySelectorAll('[data-testid="tracklist-row"], [role="row"]');
    for (const row of rows) {
      const item = extractTrackFromRow(row);
      if (!item) continue;
      if (rowMatchesCurrent(row, item) && out.length === 0) continue;
      const k = item.trackId || `${normSimple(item.title)}|${normSimple(item.artist)}`;
      if (seen.has(k)) continue;
      seen.add(k);
      item.source = "queue_panel";
      out.push(item);
      if (out.length >= 24) break;
    }
    return out;
  }

  function collectAndSendPrefetch(forceEmit = false) {
    try {
      if (!experimentalPrefetch) {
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
          if (visibleEntries.length + offscreenEntries.length >= 36) break;
        }

        if (visibleEntries.length + offscreenEntries.length < 36) {
          const links = document.querySelectorAll('main a[href*="/track/"]');
          for (const link of links) {
            if (link.closest('[data-testid="now-playing-widget"]')) continue;
            const container = findRowContainerForLink(link);
            if (container) {
              classifyAndPush(container, extractTrackFromRow(container));
            }
            if (visibleEntries.length + offscreenEntries.length >= 36) break;
          }
        }

        const ordered = visibleEntries.concat(offscreenEntries).slice(0, 15);
        pushPrefetchItems(ordered, 0, forceEmit);
        return;
      }

      // Experimental rolling detector (strictly bounded: max 10 songs after + max 5 songs before):
      // 1) Explicit Spotify Queue panel / /queue view (up to 10 ahead)
      // 2) Rows after playing song (up to 10 total ahead) + up to 5 rows immediately before playing song
      // 3) Fallback if active track isn't in <main>: up to 10 visible viewport rows
      const ordered = [];
      const seen = new Set();
      let afterCount = 0;
      let beforeCount = 0;
      const pushUnique = (item, src) => {
        if (!item) return false;
        const k = item.trackId || `${normSimple(item.title)}|${normSimple(item.artist)}`;
        if (seen.has(k)) return false;
        seen.add(k);
        item.source = item.source || src;
        item.queuePosition = ordered.length;
        ordered.push(item);
        return true;
      };

      for (const qItem of collectQueuePanelTracks()) {
        if (afterCount >= 10) break;
        if (pushUnique(qItem, "queue_panel")) {
          afterCount += 1;
        }
      }

      const mainScope = document.querySelector("main") || document.body;
      const rows = Array.from(
        mainScope.querySelectorAll('[data-testid="tracklist-row"], [role="row"]')
      );
      const parsedRows = [];
      let activeIdx = -1;
      for (const row of rows) {
        if (row.closest('[data-testid="queue-panel"]')) continue;
        const item = extractTrackFromRow(row);
        if (!item) continue;
        const idx = parsedRows.length;
        parsedRows.push({ row, item });
        if (activeIdx < 0 && rowMatchesCurrent(row, item)) {
          activeIdx = idx;
        }
      }

      if (activeIdx >= 0) {
        // Strictly up to 10 songs AFTER the current playing track
        for (let i = activeIdx + 1; i < parsedRows.length && afterCount < 10; i++) {
          if (pushUnique(parsedRows[i].item, "tracklist_after_current")) {
            afterCount += 1;
          }
        }
        // Strictly up to 5 songs BEFORE the current playing track
        for (let i = activeIdx - 1; i >= 0 && beforeCount < 5; i--) {
          if (pushUnique(parsedRows[i].item, "tracklist_nearby_above")) {
            beforeCount += 1;
          }
        }
      } else if (afterCount < 10) {
        // Fallback when current playing track is not in the currently viewed page: up to 10 visible tracks
        const vh = window.innerHeight || 900;
        const visible = [];
        for (const { row, item } of parsedRows) {
          if (rowMatchesCurrent(row, item)) continue;
          const rect = row.getBoundingClientRect ? row.getBoundingClientRect() : null;
          if (rect && rect.height > 0 && rect.bottom >= 0 && rect.top <= vh + 240) {
            visible.push(item);
          }
          if (visible.length >= 10) break;
        }
        if (visible.length < 10) {
          const links = mainScope.querySelectorAll('a[href*="/track/"]');
          for (const link of links) {
            if (link.closest('[data-testid="now-playing-widget"]')) continue;
            const container = findRowContainerForLink(link);
            const item = container ? extractTrackFromRow(container) : null;
            if (!item) continue;
            const rect = container.getBoundingClientRect ? container.getBoundingClientRect() : null;
            if (rect && rect.height > 0 && rect.bottom >= 0 && rect.top <= vh + 240) {
              visible.push(item);
            }
            if (visible.length >= 10) break;
          }
        }
        for (const item of visible) {
          if (afterCount >= 10) break;
          if (pushUnique(item, "viewport")) {
            afterCount += 1;
          }
        }
      }

      if (!ordered.length) return;
      const sig =
        (currentTrackSnapshot.trackId || currentTrackSnapshot.normTitle) +
        "|" +
        ordered
          .slice(0, 15)
          .map((x) => x.trackId || normSimple(x.title))
          .join(",");
      if (!forceEmit && sig === lastWindowSig) return;
      lastWindowSig = sig;
      queueEpoch += 1;
      pushPrefetchItems(ordered, queueEpoch, forceEmit);
    } catch (_) {}
  }

  function schedulePrefetch(delayMs = 50, forceEmit = false) {
    if (prefetchTimer) clearTimeout(prefetchTimer);
    prefetchTimer = setTimeout(() => {
      prefetchTimer = null;
      collectAndSendPrefetch(forceEmit);
    }, delayMs);
  }

  function findPlaybackSlider() {
    return (
      document.querySelector('[data-testid="playback-progressbar"] input[type="range"]') ||
      document.querySelector('[data-testid="progress-bar"] input[type="range"]') ||
      document.querySelector('[data-testid="playback-progressbar"] [role="slider"]') ||
      document.querySelector('footer [role="slider"], footer input[type="range"]') ||
      document.querySelector('[role="contentinfo"] [role="slider"], [role="contentinfo"] input[type="range"]')
    );
  }

  function findProgressBarEl() {
    const explicit = document.querySelector('[data-testid="progress-bar"]') ||
      document.querySelector('[data-testid="playback-progressbar"]');
    if (explicit) return explicit;
    const slider = findPlaybackSlider();
    return slider ? (slider.closest('[role="progressbar"]') || slider.parentElement || slider) : null;
  }

  function readTimelineMs() {
    const slider = findPlaybackSlider();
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

    if (durationMs === 0 && msPosState && msPosState.durationMs > 0) {
      durationMs = msPosState.durationMs;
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

    // Prefer W3C MediaSession positionState when recent, or exact CSS --progress-bar-transform percentage
    let barPosMs = -1;
    if (progressBar && durationMs > 0) {
      const rawPct = progressBar.style?.getPropertyValue("--progress-bar-transform") || "";
      const pct = parseFloat(rawPct);
      if (Number.isFinite(pct) && pct >= 0 && pct <= 100) {
        barPosMs = Math.round((pct / 100) * durationMs);
      }
    }

    let msComputedPosMs = -1;
    if (msPosState && msPosState.durationMs > 0 && msPosState.positionMs >= 0) {
      const elapsed = Math.max(0, Date.now() - msPosState.updatedAtMs);
      const playingNow = navigator.mediaSession?.playbackState === "playing" ||
        (activeMediaEl && !activeMediaEl.paused);
      const rate = playingNow ? (msPosState.playbackRate || 1) : 0;
      msComputedPosMs = Math.round(msPosState.positionMs + elapsed * rate);
    }

    const domTextPosMs = parseTimeStr(
      document.querySelector('[data-testid="playback-position"]')?.textContent
    );

    let positionMs = 0;
    if (barPosMs >= 0) {
      positionMs = barPosMs;
    } else if (msComputedPosMs >= 0) {
      positionMs = msComputedPosMs;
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
    const widget =
      document.querySelector('[data-testid="now-playing-widget"]') ||
      document.querySelector('footer, [role="contentinfo"]');
    const titleEl =
      document.querySelector('[data-testid="context-item-info-title"] a') ||
      document.querySelector('[data-testid="context-item-link"]') ||
      document.querySelector('[data-testid="context-item-info-title"]') ||
      widget?.querySelector('a[href*="/track/"]');
    const artistLinks = Array.from(
      document.querySelectorAll('[data-testid="context-item-info-subtitles"] a')
    );
    const fallbackArtistLinks = artistLinks.length
      ? artistLinks
      : Array.from(widget?.querySelectorAll('a[href*="/artist/"]') || []);

    const msMeta = navigator.mediaSession?.metadata;
    const msTitle = msMeta?.title?.trim() || "";
    const msArtist = msMeta?.artist?.trim() || "";
    const msAlbum = msMeta?.album?.trim() || null;
    const domTitle = titleEl?.textContent?.trim() || "";
    const domArtist = fallbackArtistLinks.map((a) => a.textContent?.trim()).filter(Boolean).join(", ");
    const docFallback = parseDocumentTitle();

    const playBtn =
      document.querySelector('[data-testid="control-button-playpause"]') ||
      widget?.querySelector('button[aria-label*="Pause"], button[aria-label*="Play"]');
    const playLabel = (playBtn?.getAttribute("aria-label") || "").toLowerCase();
    const adNode =
      document.querySelector('[data-testid="ad-slot"]') ||
      document.querySelector('[data-testid="context-item-info-ad-title"]');
    const widgetLabel = (widget?.getAttribute("aria-label") || "").toLowerCase();

    // Prefer W3C MediaSession metadata when available, falling back to semantic DOM / document.title
    const title = msTitle || domTitle || docFallback?.title || "";
    const artist = msArtist || domArtist || docFallback?.artist || "";
    const isAd =
      Boolean(adNode) ||
      widgetLabel.includes("advertisement") ||
      (document.title || "").toLowerCase().includes("advertisement") ||
      (title.toLowerCase() === "advertisement" && !artist) ||
      (title.toLowerCase() === "spotify" && !artist);

    let isPlaying = false;
    if (navigator.mediaSession?.playbackState === "playing") {
      isPlaying = true;
    } else if (navigator.mediaSession?.playbackState === "paused") {
      isPlaying = false;
    } else if (playLabel.includes("pause")) {
      isPlaying = true;
    } else if (playLabel.includes("play")) {
      isPlaying = false;
    } else if (activeMediaEl) {
      isPlaying = !activeMediaEl.paused;
    }

    let { durationMs, positionMs } = readTimelineMs();

    if (!title && !isAd) return;

    const trackId = extractTrackIdFromHref(titleEl?.getAttribute("href") || "");
    const normTitle = title.toLowerCase().replace(/\s+/g, " ").trim();
    currentTrackSnapshot = {
      trackId,
      normTitle,
      normArtist: artist.toLowerCase().replace(/\s+/g, " ").trim()
    };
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
      pendingScrubSeek = false;
      lastClickFracPosMs = -1;
      posAtPointerDownMs = -1;
    } else if (lastPlaying !== null && isPlaying !== lastPlaying) {
      kind = isPlaying ? "play" : "pause";
    } else if (reason === "slider_seek" && recentUserSeek) {
      const nearEndTransition = durationMs > 8000 && positionMs > durationMs - 2500;
      const smallJumpFromPointerDown =
        posAtPointerDownMs >= 0 && Math.abs(positionMs - posAtPointerDownMs) < 4000;
      const duplicateTarget =
        lastSeekEmittedMs >= 0 &&
        nowMs - lastSeekEmittedAt < 1500 &&
        Math.abs(positionMs - lastSeekEmittedMs) < 2500;
      if (nearEndTransition || smallJumpFromPointerDown || duplicateTarget) {
        pendingScrubSeek = false;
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
      schedulePrefetch(50, true);
      setTimeout(() => collectAndSendPrefetch(true), 450);
      setTimeout(() => collectAndSendPrefetch(true), 1300);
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
      const bar = findProgressBarEl();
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

  // Document-wide fallback pointerdown/keydown on any slider in case Spotify changes progress-bar test IDs
  document.addEventListener(
    "pointerdown",
    (e) => {
      const targetEl = e.target instanceof Element ? e.target : null;
      const bar = findProgressBarEl();
      const onSlider = Boolean(
        targetEl &&
          (targetEl.closest('[role="slider"], input[type="range"], [data-testid*="progress"]') ||
            (bar && bar.contains(targetEl)))
      );
      if (onSlider) {
        pointerSeekActive = true;
        posAtPointerDownMs = readTimelineMs().positionMs;
        lastClickFracPosMs = -1;
        lastUserInteractAt = Date.now();
      }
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
              if (prop === "metadata") msPosState = null;
              scheduleRead("mediasession_" + prop);
            }
          });
        }
      }
      if (typeof msProto.setPositionState === "function") {
        const origSetPos = msProto.setPositionState;
        msProto.setPositionState = function (state) {
          try {
            if (state && Number.isFinite(state.duration) && state.duration > 0) {
              const newPosMs = Number.isFinite(state.position) ? Math.round(state.position * 1000) : 0;
              msPosState = {
                durationMs: Math.round(state.duration * 1000),
                positionMs: newPosMs,
                playbackRate: Number.isFinite(state.playbackRate) ? state.playbackRate : 1,
                updatedAtMs: Date.now()
              };
            } else {
              msPosState = null;
            }
          } catch (_) {}
          return origSetPos.apply(this, arguments);
        };
      }
    }
  } catch (_) {}

  function ensureObserver() {
    for (const el of document.querySelectorAll("audio, video")) {
      attachMedia(el);
    }

    if (location.href !== lastHref) {
      lastHref = location.href;
      schedulePrefetch(50);
    }

    const titleEl = document.querySelector("title");
    if (titleEl && !titleObserver) {
      titleObserver = new MutationObserver(() => scheduleRead("title_mutation"));
      titleObserver.observe(titleEl, { childList: true, characterData: true, subtree: true });
    }

    const mainNode = document.querySelector("main") || document.body;
    if (mainNode && mainNode !== observedMain) {
      if (mainObserver) mainObserver.disconnect();
      observedMain = mainNode;
      mainObserver = new MutationObserver(() => schedulePrefetch(60));
      mainObserver.observe(mainNode, { childList: true, subtree: true });
      schedulePrefetch(60);
    }

    const target =
      document.querySelector('[data-testid="now-playing-bar"]') ||
      document.querySelector('[data-testid="now-playing-widget"]') ||
      document.querySelector('footer, [role="contentinfo"]') ||
      document.body;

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
      const bar = findProgressBarEl() || target;
      if (!bar.__spotappleBarHooked) {
        bar.__spotappleBarHooked = true;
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

  document.addEventListener(
    "scroll",
    () => schedulePrefetch(150, false),
    { passive: true, capture: true }
  );

  ensureObserver();
  setInterval(ensureObserver, 750);
  setInterval(() => collectAndSendPrefetch(true), 3000);
})();
"#;

#[derive(Debug, Deserialize)]
struct CdpTarget {
    id: String,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub enum BrowserCommand {
    BringToFront,
    SetBounds(WindowBounds),
    Shutdown,
}

pub struct BrowserHandle {
    pub port: u16,
    pub browser_bin: PathBuf,
    pub profile_dir: PathBuf,
    pub initial_bounds: Option<WindowBounds>,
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

    async fn apply_window_bounds(
        &self,
        http: &reqwest::Client,
        target_id: Option<&str>,
        bounds: WindowBounds,
    ) {
        let owned_target_id = if let Some(tid) = target_id {
            tid.to_string()
        } else {
            let targets = fetch_targets(http, self.port).await.unwrap_or_default();
            let Some(tid) = pick_spotify_target(&targets).map(|t| t.id.clone()) else {
                return;
            };
            tid
        };

        let Ok(resp) = http
            .get(format!("http://127.0.0.1:{}/json/version", self.port))
            .send()
            .await
        else {
            return;
        };
        let Ok(ver) = resp.json::<CdpVersion>().await else {
            return;
        };
        let Some(ws_url) = ver.ws_url else {
            return;
        };
        let Ok((mut ws, _)) = connect_async(&ws_url).await else {
            return;
        };

        let get_win = json!({
            "id": 1,
            "method": "Browser.getWindowForTarget",
            "params": {"targetId": owned_target_id}
        });
        if ws.send(Message::Text(get_win.to_string().into())).await.is_err() {
            return;
        }

        let mut window_id: Option<i64> = None;
        let mut window_state: Option<String> = None;
        for _ in 0..8 {
            let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(500), ws.next()).await
            else {
                break;
            };
            if let Message::Text(txt) = msg {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val.get("id").and_then(|v| v.as_u64()) == Some(1) {
                        window_id = val.pointer("/result/windowId").and_then(|v| v.as_i64());
                        window_state = val
                            .pointer("/result/bounds/windowState")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        break;
                    }
                }
            }
        }

        if let Some(wid) = window_id {
            if window_state.as_deref() != Some("normal") {
                let normalize = json!({
                    "id": 2,
                    "method": "Browser.setWindowBounds",
                    "params": {
                        "windowId": wid,
                        "bounds": {"windowState": "normal"}
                    }
                });
                let _ = ws.send(Message::Text(normalize.to_string().into())).await;
                for _ in 0..6 {
                    let Ok(Some(Ok(Message::Text(txt)))) =
                        tokio::time::timeout(Duration::from_millis(250), ws.next()).await
                    else {
                        break;
                    };
                    if serde_json::from_str::<Value>(&txt)
                        .ok()
                        .and_then(|v| v.get("id")?.as_u64())
                        == Some(2)
                    {
                        break;
                    }
                }
            }
            let set_rect = json!({
                "id": 3,
                "method": "Browser.setWindowBounds",
                "params": {
                    "windowId": wid,
                    "bounds": {
                        "left": bounds.x,
                        "top": bounds.y,
                        "width": bounds.width,
                        "height": bounds.height
                    }
                }
            });
            if ws.send(Message::Text(set_rect.to_string().into())).await.is_ok() {
                for _ in 0..6 {
                    let Ok(Some(Ok(Message::Text(txt)))) =
                        tokio::time::timeout(Duration::from_millis(350), ws.next()).await
                    else {
                        break;
                    };
                    if serde_json::from_str::<Value>(&txt)
                        .ok()
                        .and_then(|v| v.get("id")?.as_u64())
                        == Some(3)
                    {
                        break;
                    }
                }
            }
        }
        let _ = ws.close(None).await;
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
            let mut cmd = Command::new(&self.browser_bin);
            cmd.arg("--app=https://open.spotify.com")
                .arg(format!("--user-data-dir={}", self.profile_dir.display()));
            if let Some(b) = self.initial_bounds {
                cmd.arg(format!("--window-position={},{}", b.x, b.y))
                    .arg(format!("--window-size={},{}", b.width, b.height));
            }
            let _ = cmd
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
    initial_bounds: Option<WindowBounds>,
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
                        initial_bounds,
                        child: None,
                    };
                    if let Some(b) = initial_bounds {
                        handle.apply_window_bounds(&http, None, b).await;
                    }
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
        .arg("--disable-renderer-backgrounding");
    if let Some(b) = initial_bounds.filter(|_| !headless_probe) {
        cmd.arg(format!("--window-position={},{}", b.x, b.y))
            .arg(format!("--window-size={},{}", b.width, b.height));
    } else {
        cmd.arg("--window-size=1180,820");
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch Chrome Spotify window: {e}"))?;

    for _ in 0..80 {
        if fetch_targets(&http, port).await.is_some() {
            return Ok(BrowserHandle {
                port,
                browser_bin,
                profile_dir,
                initial_bounds,
                child: Some(child),
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Err("Timed out waiting for Spotify Chrome window CDP endpoint".to_string())
}

fn render_observer_js(allow_blank: bool, experimental_prefetch: bool) -> String {
    INJECTED_OBSERVER_JS
        .replace(
            "__SPOTAPPLE_ALLOW_BLANK__",
            if allow_blank { "true" } else { "false" },
        )
        .replace(
            "__SPOTAPPLE_EXPERIMENTAL_PREFETCH__",
            if experimental_prefetch { "true" } else { "false" },
        )
}

pub async fn run_cdp_loop(
    mut handle: BrowserHandle,
    event_tx: UnboundedSender<SpotifyEvent>,
    mut cmd_rx: UnboundedReceiver<BrowserCommand>,
    status_cb: impl Fn(&str) + Send + Sync + 'static,
    verbose: bool,
    allow_blank_origin: bool,
    experimental_prefetch: bool,
) {
    let observer_js = render_observer_js(allow_blank_origin, experimental_prefetch);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("reqwest client init");
    let mut first_attach = true;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BrowserCommand::BringToFront => handle.bring_to_front_or_reopen(&http).await,
                BrowserCommand::SetBounds(bounds) => {
                    handle.initial_bounds = Some(bounds);
                    handle.apply_window_bounds(&http, None, bounds).await;
                    handle.bring_to_front_or_reopen(&http).await;
                }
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
                        BrowserCommand::SetBounds(bounds) => {
                            handle.initial_bounds = Some(bounds);
                            handle.bring_to_front_or_reopen(&http).await;
                            handle.apply_window_bounds(&http, None, bounds).await;
                        }
                        BrowserCommand::Shutdown => {
                            handle.shutdown(&http).await;
                            return;
                        }
                    }
                    continue;
                }
            }
        };

        let target_id = target.id.clone();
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
            json!({
                "id": next_id + 2,
                "method": "Runtime.addBinding",
                "params": {"name": "__spotapple_push"}
            }),
            json!({
                "id": next_id + 3,
                "method": "Page.addScriptToEvaluateOnNewDocument",
                "params": {"source": observer_js}
            }),
            json!({
                "id": next_id + 4,
                "method": "Runtime.evaluate",
                "params": {"expression": observer_js}
            }),
        ];
        next_id += 5;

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
            if let Some(bounds) = handle.initial_bounds {
                handle
                    .apply_window_bounds(&http, Some(&target_id), bounds)
                    .await;
            }
            handle.activate_browser_window();
            log::info("[INIT] Chrome CDP attached to Spotify Web player");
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
                        Some(BrowserCommand::SetBounds(bounds)) => {
                            handle.initial_bounds = Some(bounds);
                            handle
                                .apply_window_bounds(&http, Some(&target_id), bounds)
                                .await;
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
        let prod_js = render_observer_js(false, false);
        assert!(prod_js.contains("const allowBlank = false;"));
        assert!(prod_js.contains("const experimentalPrefetch = false;"));
        assert!(!prod_js.contains("__SPOTAPPLE_ALLOW_BLANK__"));
        assert!(!prod_js.contains("__SPOTAPPLE_EXPERIMENTAL_PREFETCH__"));
        let probe_js = render_observer_js(true, true);
        assert!(probe_js.contains("const allowBlank = true;"));
        assert!(probe_js.contains("const experimentalPrefetch = true;"));
    }

    #[test]
    fn observer_has_no_adblock_or_fetch_hook_and_suppresses_mediasession_seeks() {
        let js = render_observer_js(false, true);
        assert!(!js.contains("adblock"));
        assert!(!js.contains("window.fetch"));
        assert!(js.contains("setPositionState"));
        assert!(js.contains("navigator.mediaSession"));
        assert!(!js.contains("scheduleRead(\"seeked\")"));
        assert!(js.contains("tracklist_after_current"));
        assert!(js.contains("queue_panel"));
    }
}
