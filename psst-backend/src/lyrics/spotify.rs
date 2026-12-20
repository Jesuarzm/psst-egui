//! Spotify's own lyrics: the undocumented `color-lyrics/v2` endpoint of spclient, with the library session.

use std::time::Duration;

use futures::future::BoxFuture;
use librespot_core::{error::ErrorKind, session::Session, spotify_id::SpotifyId};
use librespot_metadata::{Metadata, Track};
use serde::Deserialize;

use super::{LyricLine, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta};
use crate::words;

pub(super) struct Spotify<'s> {
    pub session: &'s Session,
}

impl LyricsProvider for Spotify<'_> {
    fn source(&self) -> LyricsSource {
        LyricsSource::Spotify
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(async move {
            let id = SpotifyId::from_base62(track.uri.trim_start_matches("spotify:track:")).map_err(|e| LyricsError::Failed(e.to_string()))?;
            fetch_with_retries(self.session, &id).await
        })
    }
}

#[derive(Deserialize)]
struct LyricsResponse {
    lyrics: LyricsBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsBody {
    #[serde(default)]
    sync_type: Option<String>,
    lines: Vec<ApiLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiLine {
    start_time_ms: String,
    #[serde(default)]
    end_time_ms: Option<String>,
    words: String,
    /// only filled for `SYLLABLE_SYNCED`; kept loose, see `words::spotify_syllables`
    #[serde(default)]
    syllables: Vec<serde_json::Value>,
}

pub(super) fn parse_spotify(bytes: &[u8]) -> Result<Lyrics, LyricsError> {
    let parsed: LyricsResponse =
        serde_json::from_slice(bytes).map_err(|e| LyricsError::Failed(e.to_string()))?;
    let lines: Vec<LyricLine> = parsed
        .lyrics
        .lines
        .into_iter()
        .filter_map(|l| {
            let ms: u64 = l.start_time_ms.parse().ok()?;
            let mut line = LyricLine::new(Duration::from_millis(ms), l.words);
            line.end = l.end_time_ms.and_then(|e| e.parse::<u64>().ok()).filter(|&e| e > ms).map(Duration::from_millis);
            if !l.syllables.is_empty() {
                if let Some(segments) = words::spotify_syllables(&line.text, ms, &l.syllables) {
                    line.words = Some(segments);
                    line.words_timed = true;
                }
            }
            Some(line)
        })
        .collect();
    if lines.is_empty() {
        return Err(LyricsError::NotFound);
    }
    // con UNSYNCED todos los `startTimeMs` vienen en 0
    let synced = match parsed.lyrics.sync_type.as_deref() {
        Some("UNSYNCED") => false,
        Some(_) => true,
        None => lines.iter().any(|l| !l.start.is_zero()),
    };
    Ok(Lyrics { lines, synced, ..Lyrics::empty(LyricsSource::Spotify) })
}

async fn fetch_once(session: &Session, id: &SpotifyId) -> Result<Lyrics, LyricsError> {
    let bytes = session.spclient().get_lyrics(id).await.map_err(|e| match e.kind {
        ErrorKind::NotFound => LyricsError::NotFound,
        _ => LyricsError::Failed(e.to_string()),
    })?;
    parse_spotify(&bytes)
}

/// Esperas antes de cada reintento ante un error temporal.
const RETRY_WAITS: [Duration; 2] = [Duration::from_millis(300), Duration::from_secs(1)];

async fn fetch_with_retries(session: &Session, id: &SpotifyId) -> Result<Lyrics, LyricsError> {
    let mut result = fetch_once(session, id).await;
    for wait in RETRY_WAITS {
        if !matches!(result, Err(LyricsError::Failed(_))) {
            break;
        }
        tokio::time::sleep(wait).await;
        result = fetch_once(session, id).await;
    }
    result
}

/// The recording's ISRC, which lets other sources find the exact track.
pub(super) async fn isrc(session: &Session, id62: &str) -> Option<String> {
    let id = SpotifyId::from_base62(id62).ok()?;
    let track = Track::get(session, &id).await.ok()?;
    track.external_ids.iter().find(|e| e.external_type.eq_ignore_ascii_case("isrc")).map(|e| e.id.clone())
}
