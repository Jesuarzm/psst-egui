//! [LRCLIB](https://lrclib.net): open, documented API; lines in LRC, sometimes with word marks.

use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;

use super::{
    http::Http, lrc::parse_lrc, matching::{same_version, DURATION_TOLERANCE}, LyricLine, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta,
};

const LRCLIB_URL: &str = "https://lrclib.net/api";

pub(super) struct Lrclib;

impl LyricsProvider for Lrclib {
    fn source(&self) -> LyricsSource {
        LyricsSource::Lrclib
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(fetch(track))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LrclibTrack {
    #[serde(default)]
    pub track_name: String,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(default)]
    pub plain_lyrics: Option<String>,
    #[serde(default)]
    pub synced_lyrics: Option<String>,
}

pub(super) fn lyrics_from_lrclib(track: LrclibTrack) -> Result<Lyrics, LyricsError> {
    let base = Lyrics::empty(LyricsSource::Lrclib);
    if track.instrumental {
        return Ok(Lyrics { instrumental: true, ..base });
    }
    if let Some(synced) = track.synced_lyrics.as_deref().filter(|t| !t.trim().is_empty()) {
        let lines = parse_lrc(synced);
        if !lines.is_empty() {
            return Ok(Lyrics { lines, synced: true, ..base });
        }
    }
    if let Some(plain) = track.plain_lyrics.as_deref().filter(|t| !t.trim().is_empty()) {
        let lines = plain
            .trim()
            .lines()
            .map(|l| LyricLine::new(Duration::ZERO, l.trim_end().to_string()))
            .collect();
        return Ok(Lyrics { lines, ..base });
    }
    Err(LyricsError::NotFound)
}

/// Busca en LRCLIB: primero la pista exacta y, si no está, el resultado de
/// búsqueda con la duración más parecida.
async fn fetch(track: &TrackMeta) -> Result<Lyrics, LyricsError> {
    let http = Http::new(LyricsSource::Lrclib);
    let secs = track.duration.as_secs_f64();
    let exact = [
        ("track_name", track.title.clone()),
        ("artist_name", track.artist.clone()),
        ("album_name", track.album.clone()),
        ("duration", format!("{}", secs.round() as u64)),
    ];
    match http.get::<LrclibTrack>(&format!("{LRCLIB_URL}/get"), &exact).await {
        Ok(found) => {
            if let Ok(lyrics) = lyrics_from_lrclib(found) {
                return Ok(lyrics);
            }
        }
        Err(LyricsError::NotFound) => {}
        Err(e) => return Err(e),
    }

    let results: Vec<LrclibTrack> = http.get(&format!("{LRCLIB_URL}/search"), &exact[..2]).await?;
    let best = results
        .into_iter()
        .filter_map(|t| {
            let diff = (t.duration? - secs).abs();
            let has_text = t.instrumental
                || t.synced_lyrics.as_deref().is_some_and(|l| !l.trim().is_empty())
                || t.plain_lyrics.as_deref().is_some_and(|l| !l.trim().is_empty());
            (diff <= DURATION_TOLERANCE.as_secs_f64() && has_text && same_version(&track.title, &t.track_name)).then_some((diff, t))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0));
    match best {
        Some((_, t)) => lyrics_from_lrclib(t),
        None => Err(LyricsError::NotFound),
    }
}
