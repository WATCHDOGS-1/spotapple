use crate::normalize::{normalize_title, score_candidate};
use serde::Deserialize;
use std::collections::HashMap;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct LibraryTrack {
    pub persistent_id: String,
    pub name: String,
    pub artist: String,
    pub duration_ms: u64,
    pub norm_title: String,
}

#[derive(Debug, Default)]
pub struct LibraryIndex {
    tracks: Vec<LibraryTrack>,
    by_norm_title: HashMap<String, Vec<usize>>,
}

#[derive(Deserialize)]
struct RawJxaLibrary {
    ids: Vec<String>,
    names: Vec<String>,
    artists: Vec<String>,
    durations: Vec<f64>,
}

impl LibraryIndex {
    pub async fn load_from_music_app() -> Result<Self, String> {
        let jxa = r#"
const m = Application("Music");
const t = m.libraryPlaylists[0].tracks;
JSON.stringify({
  ids: t.persistentID(),
  names: t.name(),
  artists: t.artist(),
  durations: t.duration()
});
"#;
        let output = Command::new("osascript")
            .args(["-l", "JavaScript", "-e", jxa])
            .output()
            .await
            .map_err(|e| format!("Failed to invoke osascript: {e}"))?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Music.app library query failed: {}", err.trim()));
        }

        let raw: RawJxaLibrary = serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("Failed to parse library JSON: {e}"))?;

        let count = raw
            .ids
            .len()
            .min(raw.names.len())
            .min(raw.artists.len())
            .min(raw.durations.len());

        let mut tracks = Vec::with_capacity(count);
        let mut by_norm_title: HashMap<String, Vec<usize>> = HashMap::with_capacity(count);

        for i in 0..count {
            let name = raw.names[i].clone();
            let norm_title = normalize_title(&name);
            let duration_ms = if raw.durations[i].is_finite() && raw.durations[i] > 0.0 {
                (raw.durations[i] * 1000.0).round() as u64
            } else {
                0
            };
            let idx = tracks.len();
            by_norm_title.entry(norm_title.clone()).or_default().push(idx);
            tracks.push(LibraryTrack {
                persistent_id: raw.ids[i].clone(),
                name,
                artist: raw.artists[i].clone(),
                duration_ms,
                norm_title,
            });
        }

        Ok(Self {
            tracks,
            by_norm_title,
        })
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn from_tracks(tracks: Vec<LibraryTrack>) -> Self {
        let mut by_norm_title: HashMap<String, Vec<usize>> = HashMap::with_capacity(tracks.len());
        for (idx, t) in tracks.iter().enumerate() {
            by_norm_title
                .entry(t.norm_title.clone())
                .or_default()
                .push(idx);
        }
        Self {
            tracks,
            by_norm_title,
        }
    }

    pub fn find_best_match(
        &self,
        sp_title: &str,
        sp_artist: &str,
        sp_album: Option<&str>,
        sp_duration_ms: u64,
    ) -> Option<(&LibraryTrack, f64)> {
        if self.tracks.is_empty() {
            return None;
        }

        let norm = normalize_title(sp_title);
        let mut best: Option<(&LibraryTrack, f64)> = None;

        if let Some(indices) = self.by_norm_title.get(&norm) {
            for &idx in indices {
                let t = &self.tracks[idx];
                let s = score_candidate(
                    sp_title,
                    sp_artist,
                    sp_album,
                    sp_duration_ms,
                    &t.name,
                    &t.artist,
                    None,
                    t.duration_ms,
                );
                if best.map_or(true, |(_, bs)| s > bs) {
                    best = Some((t, s));
                }
            }
            if let Some((t, s)) = best {
                if s >= 0.84 {
                    return Some((t, s));
                }
            }
        }

        for t in &self.tracks {
            if !t.norm_title.contains(&norm) && !norm.contains(&t.norm_title) {
                continue;
            }
            let s = score_candidate(
                sp_title,
                sp_artist,
                sp_album,
                sp_duration_ms,
                &t.name,
                &t.artist,
                None,
                t.duration_ms,
            );
            if best.map_or(true, |(_, bs)| s > bs) {
                best = Some((t, s));
            }
        }

        best.filter(|(_, s)| *s >= 0.84)
    }
}
