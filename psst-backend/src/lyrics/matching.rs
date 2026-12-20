//! Is this the same recording? Sources that search by name also return live takes, covers
//! and songs that merely share a title.

use std::time::Duration;

use super::{Lyrics, LyricsSource};

/// Accepted difference between the track and what a source has.
pub(super) const DURATION_TOLERANCE: Duration = Duration::from_secs(3);

/// Words that mark another take of a song. Both titles must agree on them.
const VERSIONS: [&str; 15] = [
    "live", "remix", "cover", "instrumental", "karaoke", "acoustic", "demo", "sped up", "slowed", "nightcore", "伴奏", "翻唱", "现场", "カラオケ",
    "カバー",
];

pub(super) fn duration_matches(a: Duration, b: Duration) -> bool {
    a.abs_diff(b) <= DURATION_TOLERANCE
}

/// Whether the lyrics can belong to a track of length `duration` (zero = unknown).
pub(super) fn fits(lyrics: &Lyrics, duration: Duration) -> bool {
    if duration.is_zero() {
        return true;
    }
    if lyrics.recording.is_some_and(|r| !duration_matches(r, duration)) {
        return false;
    }
    !lyrics.synced || lyrics.lines.last().is_none_or(|l| l.start <= duration + DURATION_TOLERANCE)
}

/// Whether the length of the recording is known to match, in lyrics that [`fits`] accepted:
/// the source says it, or only answers for the right length.
pub(super) fn checked_length(lyrics: &Lyrics) -> bool {
    lyrics.recording.is_some() || matches!(lyrics.source, LyricsSource::Spotify | LyricsSource::Lrclib | LyricsSource::Unison)
}

fn fold(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ñ' => 'n',
        'ç' => 'c',
        _ => c,
    }
}

/// Lowercase letters and digits only, without accents.
fn letters(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).map(fold).collect()
}

/// The bare song name: no "(feat. X)", "[Remastered]" or " - 2011 Mix".
fn base_title(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut out = String::new();
    let mut depth = 0usize;
    for c in lower.chars() {
        match c {
            '(' | '[' | '（' | '【' | '「' => depth += 1,
            ')' | ']' | '）' | '】' | '」' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let cut = [" - ", " feat. ", " feat ", " ft. "].iter().filter_map(|m| out.find(m)).min().unwrap_or(out.len());
    let base = letters(&out[..cut]);
    // a title that is all brackets
    if base.is_empty() { letters(title) } else { base }
}

fn has_version(title: &str, version: &str) -> bool {
    let title = title.to_lowercase();
    if !version.is_ascii() {
        return title.contains(version);
    }
    let spaced: String = title.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    let words: Vec<&str> = spaced.split_whitespace().collect();
    format!(" {} ", words.join(" ")).contains(&format!(" {version} "))
}

/// Both titles are the same kind of take (studio, live, instrumental…). Works across
/// languages, unlike [`title_matches`].
pub(super) fn same_version(wanted: &str, found: &str) -> bool {
    VERSIONS.iter().all(|v| has_version(wanted, v) == has_version(found, v))
}

/// The track is a version without vocals, which shares length and name with the sung one.
pub(super) fn without_vocals(title: &str) -> bool {
    ["instrumental", "karaoke", "伴奏", "カラオケ"].iter().any(|v| has_version(title, v))
}

pub(super) fn title_matches(wanted: &str, found: &str) -> bool {
    base_title(wanted) == base_title(found) && same_version(wanted, found)
}

/// `found` may list several artists in any notation.
pub(super) fn artist_matches(wanted: &str, found: &str) -> bool {
    let (wanted, found) = (letters(wanted), letters(found));
    !wanted.is_empty() && !found.is_empty() && (found.contains(&wanted) || wanted.contains(&found))
}

#[cfg(test)]
mod tests {
    use super::{super::LyricLine, *};

    #[test]
    fn titles() {
        assert!(title_matches("Paper Harbor", "paper harbor (feat. Somebody)"));
        assert!(title_matches("Paper Harbor - Remastered 2011", "Paper Harbor"));
        assert!(title_matches("Corazón de Sal", "Corazon de sal"));
        assert!(title_matches("(Untitled)", "untitled"));
        assert!(!title_matches("Paper Harbor", "Paper Harbor (Live)"));
        assert!(title_matches("Paper Harbor (Live at Home)", "Paper Harbor - Live"));
        assert!(!title_matches("Paper Harbor", "Paper Harbour Lights"));
        // "live" inside another word, or in both names
        assert!(title_matches("Alive Again", "Alive Again"));
        assert!(title_matches("Live Wires", "Live Wires"));
        assert!(!title_matches("紙の港", "紙の港 (カラオケ)"));
    }

    #[test]
    fn versions_across_languages() {
        assert!(same_version("Kami no Minato", "紙の港"));
        assert!(!same_version("Kami no Minato (Live)", "紙の港"));
        assert!(without_vocals("Paper Harbor - Instrumental Version") && without_vocals("紙の港（カラオケ）"));
        assert!(!without_vocals("Paper Harbor"));
    }

    #[test]
    fn artists() {
        assert!(artist_matches("The Inventeds", "Someone、The Inventeds"));
        assert!(artist_matches("Señal", "senal & friends"));
        assert!(!artist_matches("The Inventeds", "Another Band"));
        assert!(!artist_matches("", "Another Band"));
    }

    #[test]
    fn lyrics_fit_the_track() {
        let secs = Duration::from_secs;
        let mut l = Lyrics { synced: true, lines: vec![LyricLine::new(secs(100), "x".into())], ..Lyrics::empty(LyricsSource::Kugou) };
        assert!(fits(&l, secs(120)));
        assert!(!fits(&l, secs(90)), "a line after the end of the track");
        l.recording = Some(secs(122));
        assert!(fits(&l, secs(120)));
        l.recording = Some(secs(130));
        assert!(!fits(&l, secs(120)));
        assert!(fits(&l, Duration::ZERO), "unknown length");
    }
}
