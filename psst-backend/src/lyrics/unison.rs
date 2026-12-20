//! [Unison](https://unison.betterlyrics.org): lyrics submitted and voted by its community.
//! Its terms ask apps to credit Unison and the submitter next to the lyrics ([`Credit`]).

use futures::future::BoxFuture;
use serde::Deserialize;

use super::{http::Http, lrc::parse_lrc, matching::same_version, ttml, Credit, LyricLine, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta};

const SITE: &str = "https://unison.betterlyrics.org";

pub(super) struct Unison;

#[derive(Deserialize)]
struct Response {
    data: Entry,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    #[serde(default)]
    song: Option<String>,
    lyrics: String,
    format: String,
    #[serde(default)]
    video_id: Option<String>,
    #[serde(default)]
    submitter: Option<Submitter>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Submitter {
    #[serde(default)]
    key_id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

impl LyricsProvider for Unison {
    fn source(&self) -> LyricsSource {
        LyricsSource::Unison
    }

    fn uses_isrc(&self) -> bool {
        true
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(async move {
            // the server only returns entries within 2 s of `duration`
            let mut query = vec![
                ("song", track.title.clone()),
                ("artist", track.artist.clone()),
                ("duration", track.duration.as_secs_f64().round().to_string()),
            ];
            if let Some(isrc) = track.isrc.clone().filter(|i| !i.is_empty()) {
                query.push(("isrc", isrc));
            }
            let response: Response = Http::new(self.source()).get(&format!("{SITE}/lyrics"), &query).await?;
            if response.data.song.as_deref().is_some_and(|title| !same_version(&track.title, title)) {
                return Err(LyricsError::NotFound);
            }
            decode(response)
        })
    }
}

/// `SITE/path/id`, only for ids that can't change the rest of the address.
fn page(path: &str, id: Option<String>) -> Option<String> {
    let id = id.filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))?;
    Some(format!("{SITE}/{path}/{id}"))
}

fn decode(response: Response) -> Result<Lyrics, LyricsError> {
    let entry = response.data;
    let source = LyricsSource::Unison;
    let lyrics = match entry.format.as_str() {
        // no `recording`: these files are made by hand and their `dur` is often the last line
        "ttml" => Lyrics::from_ttml(source, ttml::parse(&entry.lyrics).map_err(LyricsError::Failed)?),
        "lrc" => Lyrics { lines: parse_lrc(&entry.lyrics), synced: true, ..Lyrics::empty(source) },
        _ => {
            let lines = entry.lyrics.trim().lines().map(|l| LyricLine::new(Default::default(), l.trim_end().into())).collect();
            Lyrics { lines, ..Lyrics::empty(source) }
        }
    };
    let (key, name) = entry.submitter.map_or((None, None), |s| (s.key_id, s.display_name));
    let credit = Credit {
        url: page("song", entry.video_id),
        contributor: name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()),
        contributor_url: page("curator", key),
    };
    Lyrics { credit: Some(credit), ..lyrics }.or_not_found()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(format: &str, lyrics: &str) -> Result<Lyrics, LyricsError> {
        let json = serde_json::json!({"success": true, "data": {"id": 1, "videoId": "abc_DEF-123", "lyrics": lyrics, "format": format,
            "submitter": {"keyId": "00ff", "displayName": " Invented Person "}}});
        decode(serde_json::from_value(json).unwrap())
    }

    #[test]
    fn formats_and_credit() {
        let l = entry("ttml", r#"<tt><body dur="3"><p begin="1"><span begin="1">Wet </span><span begin="2">ink</span></p></body></tt>"#).unwrap();
        assert_eq!(l.sync_level(), super::super::SyncLevel::Word);
        assert_eq!(l.recording, None);
        let credit = l.credit.unwrap();
        assert_eq!(credit.url.as_deref(), Some("https://unison.betterlyrics.org/song/abc_DEF-123"));
        assert_eq!(credit.contributor.as_deref(), Some("Invented Person"));
        assert_eq!(credit.contributor_url.as_deref(), Some("https://unison.betterlyrics.org/curator/00ff"));
        assert!(entry("lrc", "[00:01.00]Wet ink").unwrap().synced);
        let plain = entry("plain", "Wet ink\nDry sand").unwrap();
        assert!(!plain.synced && plain.lines.len() == 2);
        assert!(matches!(entry("lrc", "no times"), Err(LyricsError::NotFound)));
    }

    #[test]
    fn odd_ids_make_no_link() {
        assert_eq!(page("song", Some("../x?y".into())), None);
        assert_eq!(page("song", None), None);
    }
}
