//! YouTube Music: the undocumented API of its own clients, without an account. Lines are
//! timed, words aren't. Search song → its lyrics tab → lyrics page (only the mobile client
//! gets the times).

use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{json, Value};

use super::{
    http::Http,
    matching::{artist_matches, duration_matches, title_matches},
    LyricLine, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta,
};

const API: &str = "https://music.youtube.com/youtubei/v1";
/// search filter: songs only, no videos
const SONGS_ONLY: &str = "EgWKAQIIAWoMEA4QChADEAQQCRAF";

// Field masks: the whole pages weigh 20-600 KB.
const SEARCH_FIELDS: &str = "contents.tabbedSearchResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicShelfRenderer.contents.musicResponsiveListItemRenderer(playlistItemData.videoId,flexColumns.musicResponsiveListItemFlexColumnRenderer.text.runs.text)";
const TABS_FIELDS: &str = "contents.singleColumnMusicWatchNextResultsRenderer.tabbedRenderer.watchNextTabbedResultsRenderer.tabs.tabRenderer(unselectable,endpoint.browseEndpoint.browseId)";
const LYRICS_FIELDS: &str = "contents.elementRenderer.newElement.type.componentType.model.timedLyricsModel.lyricsData.timedLyricsData(lyricLine,cueRange)";

pub(super) struct YoutubeMusic;

impl LyricsProvider for YoutubeMusic {
    fn source(&self) -> LyricsSource {
        LyricsSource::YoutubeMusic
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(fetch(track))
    }
}

async fn fetch(track: &TrackMeta) -> Result<Lyrics, LyricsError> {
    let http = Http::new(LyricsSource::YoutubeMusic);
    let web = json!({"client": {"clientName": "WEB_REMIX", "clientVersion": "1.20261201.01.00", "hl": language(track)}});
    let mobile = json!({"client": {"clientName": "ANDROID_MUSIC", "clientVersion": "7.21.50", "hl": "en"}});

    let body = json!({"context": web, "query": format!("{} {}", track.title, track.artist), "params": SONGS_ONLY});
    let results = call(&http, "search", SEARCH_FIELDS, body).await?;
    let (video, length) = pick_song(&results, track).ok_or(LyricsError::NotFound)?;

    let next = call(&http, "next", TABS_FIELDS, json!({"context": web, "videoId": video})).await?;
    let page = lyrics_page(&next).ok_or(LyricsError::NotFound)?;

    let lyrics = call(&http, "browse", LYRICS_FIELDS, json!({"context": mobile, "browseId": page})).await?;
    Ok(Lyrics { recording: Some(length), ..decode(&lyrics)? })
}

async fn call(http: &Http, endpoint: &str, fields: &str, body: Value) -> Result<Value, LyricsError> {
    http.post(&format!("{API}/{endpoint}?prettyPrint=false"), &[("X-Goog-FieldMask", fields)], &body).await
}

/// Names come localized: ask in the song's own language, or they won't match.
fn language(track: &TrackMeta) -> &'static str {
    let name = format!("{}{}", track.title, track.artist);
    if name.chars().any(|c| matches!(c as u32, 0xAC00..=0xD7AF | 0x1100..=0x11FF)) {
        "ko"
    } else if name.chars().any(|c| matches!(c as u32, 0x3040..=0x30FF | 0x4E00..=0x9FFF)) {
        "ja"
    } else {
        "en"
    }
}

/// Every value under `key`, at any depth: the nesting changes often, the names don't.
fn find_all<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if k == key {
                    out.push(v);
                } else {
                    find_all(v, key, out);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| find_all(v, key, out)),
        _ => {}
    }
}

fn collect<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    let mut out = Vec::new();
    find_all(value, key, &mut out);
    out
}

/// `3:19` or `1:02:03`.
fn clock(text: &str) -> Option<Duration> {
    let parts: Vec<u64> = text.trim().split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    (2..=3).contains(&parts.len()).then(|| Duration::from_secs(parts.iter().fold(0, |t, p| t * 60 + p)))
}

/// The result closest in length among the ones with the same title and artist. A row has
/// the title in one column and "artist • album • 3:19" in the next.
fn pick_song(results: &Value, track: &TrackMeta) -> Option<(String, Duration)> {
    collect(results, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|row| {
            let columns = row["flexColumns"].as_array()?;
            let text = |i: usize| -> Option<String> { Some(collect(columns.get(i)?, "text").into_iter().flat_map(|t| collect(t, "text")).filter_map(Value::as_str).collect()) };
            let (title, details) = (text(0)?, text(1)?);
            let length = clock(details.rsplit('•').next()?)?;
            let same = title_matches(&track.title, &title)
                && artist_matches(&track.artist, details.split('•').next()?)
                && duration_matches(length, track.duration);
            let video = row["playlistItemData"]["videoId"].as_str()?;
            same.then(|| (video.to_string(), length))
        })
        .min_by_key(|(_, length)| length.abs_diff(track.duration))
}

fn lyrics_page(next: &Value) -> Option<&str> {
    collect(next, "tabRenderer")
        .into_iter()
        .filter(|tab| tab["unselectable"].as_bool() != Some(true))
        .filter_map(|tab| tab["endpoint"]["browseEndpoint"]["browseId"].as_str())
        .find(|id| id.starts_with("MPLY"))
}

fn decode(page: &Value) -> Result<Lyrics, LyricsError> {
    let ms = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    let mut lines: Vec<LyricLine> = collect(page, "timedLyricsData")
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|row| {
            let start = ms(&row["cueRange"]["startTimeMilliseconds"])?;
            let text = row["lyricLine"].as_str()?.trim();
            // a music note marks a break
            let text = if text == "♪" { "" } else { text };
            let mut line = LyricLine::new(Duration::from_millis(start), text.to_string());
            line.end = ms(&row["cueRange"]["endTimeMilliseconds"]).filter(|&e| e > start).map(Duration::from_millis);
            Some(line)
        })
        .collect();
    lines.sort_by_key(|l| l.start);
    Lyrics { lines, synced: true, ..Lyrics::empty(LyricsSource::YoutubeMusic) }.or_not_found()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, title: &str, details: &[&str]) -> Value {
        let column = |runs: Vec<Value>| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id},
            "flexColumns": [column(vec![json!({"text": title})]), column(details.iter().map(|d| json!({"text": d})).collect())]}})
    }

    fn track() -> TrackMeta {
        TrackMeta {
            uri: String::new(),
            title: "Paper Harbor".into(),
            artist: "The Inventeds".into(),
            album: String::new(),
            duration: Duration::from_secs(199),
            isrc: None,
        }
    }

    #[test]
    fn picks_the_matching_song() {
        let results = json!({"contents": [
            row("live", "Paper Harbor (Live)", &["The Inventeds", " • ", "Album", " • ", "3:19"]),
            row("long", "Paper Harbor", &["The Inventeds", " • ", "Album", " • ", "4:50"]),
            row("near", "Paper Harbor", &["Guest", " & ", "The Inventeds", " • ", "Album", " • ", "3:21"]),
            row("good", "Paper Harbor", &["The Inventeds", " • ", "Album", " • ", "3:19"])]});
        assert_eq!(pick_song(&results, &track()), Some(("good".into(), Duration::from_secs(199))));
        assert_eq!(pick_song(&json!({}), &track()), None);
    }

    #[test]
    fn finds_the_lyrics_tab() {
        let tab = |id: &str, off: bool| json!({"tabRenderer": {"unselectable": off, "endpoint": {"browseEndpoint": {"browseId": id}}}});
        assert_eq!(lyrics_page(&json!([tab("MPTRx", false), tab("MPLYt_1", false)])), Some("MPLYt_1"));
        assert_eq!(lyrics_page(&json!([tab("MPLYt_1", true)])), None);
    }

    #[test]
    fn timed_lines() {
        let page = json!({"a": [{"timedLyricsData": [
            {"lyricLine": "♪", "cueRange": {"startTimeMilliseconds": "4000", "endTimeMilliseconds": "6000"}},
            {"lyricLine": "Copper rain", "cueRange": {"startTimeMilliseconds": "1000", "endTimeMilliseconds": "3500"}}]}]});
        let l = decode(&page).unwrap();
        assert_eq!(l.lines[0].text, "Copper rain");
        assert_eq!(l.lines[0].end, Some(Duration::from_millis(3_500)));
        assert_eq!(l.lines[1].text, "");
        assert!(matches!(decode(&json!({})), Err(LyricsError::NotFound)));
    }

    #[test]
    fn clock_times() {
        assert_eq!(clock(" 3:19"), Some(Duration::from_secs(199)));
        assert_eq!(clock("1:00:01"), Some(Duration::from_secs(3601)));
        assert_eq!(clock("Album"), None);
    }
}
