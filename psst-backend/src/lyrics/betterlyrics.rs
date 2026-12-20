//! [Better Lyrics](https://docs.betterlyrics.org): TTML with word times. Without an API key
//! (they aren't issued) it only answers for songs it already has; anything else is a 401.

use futures::future::BoxFuture;
use reqwest::StatusCode;
use serde::Deserialize;

use super::{http::Http, ttml, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta};

const URL: &str = "https://api.betterlyrics.org/getLyrics";

pub(super) struct BetterLyrics;

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    ttml: String,
}

impl LyricsProvider for BetterLyrics {
    fn source(&self) -> LyricsSource {
        LyricsSource::BetterLyrics
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(async move {
            let query = [
                ("s", track.title.clone()),
                ("a", track.artist.clone()),
                ("al", track.album.clone()),
                ("d", track.duration.as_secs_f64().round().to_string()),
            ];
            let http = Http::new(self.source()).missing_on(&[StatusCode::UNAUTHORIZED]);
            decode(http.get(URL, &query).await?)
        })
    }
}

fn decode(response: Response) -> Result<Lyrics, LyricsError> {
    if response.ttml.trim().is_empty() {
        return Err(LyricsError::NotFound);
    }
    let parsed = ttml::parse(&response.ttml).map_err(LyricsError::Failed)?;
    Lyrics { recording: parsed.duration, ..Lyrics::from_ttml(LyricsSource::BetterLyrics, parsed) }.or_not_found()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttml_inside_json() {
        let json = r#"{"ttml":"<tt><body dur=\"90\"><p begin=\"2\" end=\"3\">Quiet stairs</p></body></tt>","score":0.9}"#;
        let l = decode(serde_json::from_str(json).unwrap()).unwrap();
        assert!(l.synced && l.lines[0].text == "Quiet stairs");
        assert_eq!(l.recording, Some(std::time::Duration::from_secs(90)));
        assert!(matches!(decode(serde_json::from_str("{}").unwrap()), Err(LyricsError::NotFound)));
        let empty = r#"{"ttml":"<tt><body/></tt>"}"#;
        assert!(matches!(decode(serde_json::from_str(empty).unwrap()), Err(LyricsError::NotFound)));
    }
}
