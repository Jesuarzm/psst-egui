//! Lyrics on disk, one JSON per track, in `~/.cache/psst-tui/lyrics/`.

use std::{env, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

use super::{Credit, LyricLine, Lyrics, LyricsSource, SourceTranslation};
use crate::words;

/// Older entries have only `ms` and `text`; the rest defaults.
#[derive(Serialize, Deserialize)]
struct CachedLine {
    ms: u64,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_ms: Option<u64>,
    /// only word times that came from the source; estimates are recomputed on load
    #[serde(default, skip_serializing_if = "Option::is_none")]
    words: Option<Vec<(u64, String)>>,
}

#[derive(Serialize, Deserialize)]
struct CachedLyrics {
    lines: Vec<CachedLine>,
    synced: bool,
    source: LyricsSource,
    #[serde(default)]
    instrumental: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    translations: Vec<SourceTranslation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    romanization: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credit: Option<Credit>,
    /// when to look again for a version with word times, in Unix seconds; none = never looked
    #[serde(default, skip_serializing_if = "Option::is_none")]
    improve_after: Option<u64>,
}

fn cache_path(track_id: &str) -> PathBuf {
    let dir = PathBuf::from(format!("{}/.cache/psst-tui/lyrics", env::var("HOME").unwrap_or_default()));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{track_id}.json"))
}

/// The lyrics and when to look for a better version (see [`store_cached`]).
pub(super) fn load_cached(track_id: &str) -> Option<(Lyrics, Option<u64>)> {
    lyrics_from_json(&std::fs::read_to_string(cache_path(track_id)).ok()?)
}

pub(super) fn lyrics_from_json(raw: &str) -> Option<(Lyrics, Option<u64>)> {
    let cached: CachedLyrics = serde_json::from_str(raw).ok()?;
    let improve_after = cached.improve_after;
    let lyrics = Lyrics {
        lines: cached
            .lines
            .into_iter()
            .map(|l| {
                let mut line = LyricLine::new(Duration::from_millis(l.ms), l.text);
                line.end = l.end_ms.map(Duration::from_millis);
                let segments: Option<Vec<words::Segment>> =
                    l.words.map(|w| w.into_iter().map(|(ms, t)| (Duration::from_millis(ms), t)).collect());
                // a malformed entry falls back to an estimate instead of misaligned highlighting
                if let Some(segments) = segments.filter(|s| s.iter().map(|(_, t)| t.as_str()).collect::<String>() == line.text) {
                    line.words = Some(segments);
                    line.words_timed = true;
                }
                line
            })
            .collect(),
        synced: cached.synced,
        source: cached.source,
        instrumental: cached.instrumental,
        translations: cached.translations,
        romanization: cached.romanization,
        credit: cached.credit,
        recording: None,
    };
    Some((lyrics, improve_after))
}

/// `improve_after`: Unix seconds; `None` when nobody looked for word times.
pub(super) fn store_cached(track_id: &str, lyrics: &Lyrics, improve_after: Option<u64>) {
    let Some(json) = lyrics_to_json(lyrics, improve_after) else { return };
    let path = cache_path(track_id);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub(super) fn lyrics_to_json(lyrics: &Lyrics, improve_after: Option<u64>) -> Option<String> {
    let cached = CachedLyrics {
        lines: lyrics
            .lines
            .iter()
            .map(|l| CachedLine {
                ms: l.start.as_millis() as u64,
                text: l.text.clone(),
                end_ms: l.end.map(|e| e.as_millis() as u64),
                words: l
                    .words
                    .as_ref()
                    .filter(|_| l.words_timed)
                    .map(|w| w.iter().map(|(t, s)| (t.as_millis() as u64, s.clone())).collect()),
            })
            .collect(),
        synced: lyrics.synced,
        source: lyrics.source,
        instrumental: lyrics.instrumental,
        translations: lyrics.translations.clone(),
        romanization: lyrics.romanization.clone(),
        credit: lyrics.credit.clone(),
        improve_after,
    };
    serde_json::to_string(&cached).ok()
}
