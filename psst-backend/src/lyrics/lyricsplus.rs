//! [LyricsPlus](https://github.com/ibratabian17/LyricsPlus): gathers lyrics from several
//! services (Apple Music, QQ Music…), mostly with word times. Without a key, from its public
//! instance or another one chosen in the settings.

use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;

use super::{
    http::Http,
    matching::same_version,
    timed::{assemble, word_line, Piece, TimedLine},
    ttml::parse_time,
    LyricLine, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta,
};

pub(super) const DEFAULT_URL: &str = "https://lyricsplus.binimum.org";
pub(super) const PATH: &str = "/v2/lyrics/get";

pub(super) struct LyricsPlus {
    /// base URL of the instance
    pub url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    /// `Word`, `Line` or `None`
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    lyrics: Vec<Line>,
    #[serde(default)]
    metadata: Metadata,
    #[serde(default)]
    processing_time: Processing,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    total_duration: Option<serde_json::Value>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Processing {
    #[serde(default)]
    selected_song_metadata: Option<Selected>,
}

#[derive(Deserialize)]
struct Selected {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
}

/// Times in ms, absolute.
#[derive(Deserialize)]
struct Line {
    #[serde(default)]
    time: Option<f64>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    syllabus: Option<Vec<Syllable>>,
    #[serde(default)]
    translation: Option<Extra>,
    #[serde(default)]
    transliteration: Option<Extra>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Syllable {
    time: f64,
    text: String,
    #[serde(default)]
    is_background: bool,
}

#[derive(Deserialize)]
struct Extra {
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

impl LyricsProvider for LyricsPlus {
    fn source(&self) -> LyricsSource {
        LyricsSource::LyricsPlus
    }

    fn uses_isrc(&self) -> bool {
        true
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(async move {
            let mut query = vec![
                ("title", track.title.clone()),
                ("artist", track.artist.clone()),
                ("album", track.album.clone()),
                ("duration", format!("{:.3}", track.duration.as_secs_f64())),
            ];
            if let Some(isrc) = track.isrc.clone().filter(|i| !i.is_empty()) {
                query.push(("isrc", isrc));
            }
            let response: Response = Http::new(self.source()).get(&format!("{}{PATH}", self.url), &query).await?;
            let found = [response.metadata.title.as_deref(), response.processing_time.selected_song_metadata.as_ref().and_then(|s| s.title.as_deref())];
            if found.into_iter().flatten().any(|title| !same_version(&track.title, title)) {
                return Err(LyricsError::NotFound);
            }
            decode(response)
        })
    }
}

/// Seconds, or milliseconds when too large to be a song in seconds.
fn song_length(value: f64) -> Option<Duration> {
    let secs = if value > 10_000.0 { value / 1000.0 } else { value };
    (secs.is_finite() && secs > 0.0).then(|| Duration::from_secs_f64(secs))
}

fn decode(response: Response) -> Result<Lyrics, LyricsError> {
    let synced = response.kind != "None" && response.lyrics.iter().all(|l| l.time.is_some());
    let entries = response.lyrics.into_iter().map(|source| {
        // `as` saturates: no negative or huge times
        let start = source.time.unwrap_or(0.0) as u64;
        let end = source.duration.filter(|d| *d > 0.0).map(|d| start + d as u64);
        let mut lead: Vec<Piece> = Vec::new();
        let mut backing: Vec<Piece> = Vec::new();
        for s in source.syllabus.unwrap_or_default() {
            if s.is_background { &mut backing } else { &mut lead }.push((s.time as u64, s.text));
        }
        let bare = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let spelled: String = lead.iter().map(|(_, t)| bare(t)).collect();
        // syllables that don't spell the line are no use for highlighting it
        let usable = synced && !spelled.is_empty() && (!backing.is_empty() || spelled == bare(&source.text));
        let line = usable.then(|| word_line(start, end, lead, backing)).flatten().unwrap_or_else(|| {
            let mut line = LyricLine::new(Duration::from_millis(if synced { start } else { 0 }), source.text.trim().to_string());
            line.end = end.filter(|_| synced).map(Duration::from_millis);
            line
        });
        let translation = source.translation.and_then(|t| Some((t.lang.unwrap_or_default(), t.text?)));
        TimedLine { line, translations: translation.into_iter().collect(), romanization: source.transliteration.and_then(|t| t.text) }
    });
    let (lines, translations, romanization) = assemble(entries.collect());
    let total = response.metadata.total_duration.and_then(|v| v.as_f64().and_then(song_length).or_else(|| parse_time(v.as_str()?).map(Duration::from_millis)));
    let recording = response.processing_time.selected_song_metadata.and_then(|s| song_length(s.duration?)).or(total).filter(|d| !d.is_zero());
    Lyrics { lines, synced, translations, romanization, recording, ..Lyrics::empty(LyricsSource::LyricsPlus) }.or_not_found()
}

#[cfg(test)]
mod tests {
    use super::{super::SyncLevel, *};

    #[test]
    fn words_backing_and_extras() {
        let json = r#"{"type":"Word","metadata":{"source":"Apple","totalDuration":"2:00.500"},"lyrics":[
            {"time":1000,"duration":1500,"text":"紙の 船","syllabus":[{"time":1000,"duration":500,"text":"紙の "},{"time":1600,"duration":900,"text":"船"}],
             "element":{"key":"L1"},"translation":{"lang":"es","text":"Barco de papel"},"transliteration":{"lang":"ja-Latn","text":"kami no fune"}},
            {"time":4000,"duration":2000,"text":"Slow tide (tide)","syllabus":[{"time":4000,"duration":500,"text":"Slow "},{"time":4600,"duration":500,"text":"tide"},
             {"time":5000,"duration":900,"text":"(tide)","isBackground":true}],"translation":null}]}"#;
        let l = decode(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(l.sync_level(), SyncLevel::Word);
        assert_eq!(l.recording, Some(Duration::from_millis(120_500)));
        assert_eq!(l.lines[1].text, "Slow tide (tide)");
        assert_eq!(l.lines[0].end, Some(Duration::from_millis(2_500)));
        assert_eq!(l.translations[0].lines, vec!["Barco de papel".to_string(), String::new()]);
        assert_eq!(l.romanization.unwrap()[0], "kami no fune");
    }

    #[test]
    fn line_timing_bad_syllables_and_plain() {
        let json = r#"{"type":"Line","processingTime":{"selectedSongMetadata":{"duration":213000}},"lyrics":[
            {"time":1000,"duration":0,"text":"Copper rain","syllabus":[]},
            {"time":2000,"text":"Two roofs","syllabus":[{"time":2000,"text":"Other"}]}]}"#;
        let l = decode(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(l.sync_level(), SyncLevel::Line);
        assert_eq!(l.recording, Some(Duration::from_secs(213)));
        assert!(l.lines.iter().all(|l| l.words.is_none() && l.end.is_none()));
        let l = decode(serde_json::from_str(r#"{"type":"None","lyrics":[{"text":"Copper rain"},{"text":"Two roofs"}]}"#).unwrap()).unwrap();
        assert_eq!(l.sync_level(), SyncLevel::Unsynced);
        assert!(matches!(decode(serde_json::from_str(r#"{"type":"Line","lyrics":[]}"#).unwrap()), Err(LyricsError::NotFound)));
    }
}
