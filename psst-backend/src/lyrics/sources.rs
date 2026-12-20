//! Which sources to use, in what order, and where LyricsPlus lives: the user's choice.

use super::{health, lyricsplus, not_found, LyricsSource};

/// One source in the user's order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SourceChoice {
    pub source: LyricsSource,
    pub enabled: bool,
}

/// What a search needs to know about the sources.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    /// the ones in use, in priority order
    pub order: Vec<LyricsSource>,
    /// base URL of the LyricsPlus instance; `None` = the public one
    pub lyricsplus_url: Option<String>,
}

impl LyricsSource {
    /// Name in settings.json: don't change them.
    fn as_setting(self) -> &'static str {
        match self {
            LyricsSource::Spotify => "spotify",
            LyricsSource::LyricsPlus => "lyricsplus",
            LyricsSource::BetterLyrics => "betterlyrics",
            LyricsSource::Lrclib => "lrclib",
            LyricsSource::Kugou => "kugou",
            LyricsSource::YoutubeMusic => "youtubemusic",
            LyricsSource::Unison => "unison",
        }
    }
}

/// Every source, from the saved order and the ones turned off. Unknown names are ignored, and
/// sources missing from the order (new ones) go at the end.
pub fn choices_from_settings(order: &[String], off: &[String]) -> Vec<SourceChoice> {
    let position = |s: LyricsSource| order.iter().position(|name| name == s.as_setting()).unwrap_or(usize::MAX);
    let mut sources = LyricsSource::ALL;
    sources.sort_by_key(|s| position(*s));
    sources.map(|source| SourceChoice { source, enabled: !off.iter().any(|name| name == source.as_setting()) }).to_vec()
}

/// The other way round: `(order, off)`.
pub fn choices_to_settings(choices: &[SourceChoice]) -> (Vec<String>, Vec<String>) {
    let name = |c: &SourceChoice| c.source.as_setting().to_string();
    (choices.iter().map(name).collect(), choices.iter().filter(|c| !c.enabled).map(name).collect())
}

/// The default order, with each source as on or off as it was.
pub fn in_default_order(choices: &[SourceChoice]) -> Vec<SourceChoice> {
    let mut choices = choices.to_vec();
    choices.sort_by_key(|c| LyricsSource::ALL.iter().position(|s| *s == c.source));
    choices
}

pub const DEFAULT_LYRICSPLUS_URL: &str = lyricsplus::DEFAULT_URL;

/// Base URL of a LyricsPlus instance from what the user typed, which may be the whole address
/// of a request. `Ok(None)` = empty, or the public instance; `Err` = not a web address.
pub fn parse_lyricsplus_url(typed: &str) -> Result<Option<String>, ()> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Ok(None);
    }
    let with_scheme = if typed.contains("://") { typed.to_string() } else { format!("https://{typed}") };
    let mut url = reqwest::Url::parse(&with_scheme).map_err(|_| ())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) || typed.contains(char::is_whitespace) {
        return Err(());
    }
    url.set_query(None);
    url.set_fragment(None);
    let base = url.as_str().trim_end_matches('/');
    let base = base.strip_suffix(lyricsplus::PATH).unwrap_or(base).trim_end_matches('/');
    Ok(Some(base.to_string()).filter(|b| b != DEFAULT_LYRICSPLUS_URL))
}

/// Starts over with a source that was just turned on or moved to another address: forgets its
/// failures and the songs it didn't have.
pub fn forget_answers(source: LyricsSource) {
    not_found().lock().unwrap().retain(|(_, s)| *s != source);
    health::health().forget(source);
}

#[cfg(test)]
mod tests {
    use super::*;
    use LyricsSource::*;

    #[test]
    fn choices_survive_unknown_missing_and_repeated_names() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let all = |c: &[SourceChoice]| c.iter().map(|c| c.source).collect::<Vec<_>>();
        let default = choices_from_settings(&[], &[]);
        assert_eq!(all(&default), LyricsSource::ALL);
        assert!(default.iter().all(|c| c.enabled));

        let c = choices_from_settings(&names(&["unison", "gone", "lrclib", "unison"]), &names(&["lrclib", "gone"]));
        assert_eq!(all(&c), [Unison, Lrclib, Spotify, LyricsPlus, BetterLyrics, Kugou, YoutubeMusic]);
        assert_eq!(c.iter().filter(|c| !c.enabled).map(|c| c.source).collect::<Vec<_>>(), [Lrclib]);

        let (order, off) = choices_to_settings(&c);
        assert_eq!(choices_from_settings(&order, &off), c);
        // the order goes back, the switches stay
        let reset = in_default_order(&c);
        assert_eq!(all(&reset), LyricsSource::ALL);
        assert!(!reset[3].enabled && reset[0].enabled);
    }

    #[test]
    fn lyricsplus_address() {
        let ok = |s: &str| parse_lyricsplus_url(s).unwrap();
        assert_eq!(ok("  "), None);
        assert_eq!(ok(DEFAULT_LYRICSPLUS_URL), None);
        assert_eq!(ok("https://lyrics.example.org/").as_deref(), Some("https://lyrics.example.org"));
        assert_eq!(ok("lyrics.example.org").as_deref(), Some("https://lyrics.example.org"));
        assert_eq!(ok("http://localhost:3000/api/").as_deref(), Some("http://localhost:3000/api"));
        assert_eq!(ok("https://lyrics.example.org/v2/lyrics/get?title=x").as_deref(), Some("https://lyrics.example.org"));
        for bad in ["ftp://example.org", "https://", "not a url", "file:///etc/passwd"] {
            assert!(parse_lyricsplus_url(bad).is_err(), "{bad}");
        }
    }
}
