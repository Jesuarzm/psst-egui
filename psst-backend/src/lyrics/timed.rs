//! Building blocks shared by the parsers with word times: lines that carry their own
//! translation and romanization until they are sorted.

use std::time::Duration;

use super::{LyricLine, SourceTranslation};
use crate::words;

/// `(start_ms, text)`
pub(super) type Piece = (u64, String);

pub(super) struct TimedLine {
    pub line: LyricLine,
    /// `(language, text)`
    pub translations: Vec<(String, String)>,
    pub romanization: Option<String>,
}

/// A line from its word pieces. Backing vocals, which overlap the lead, go after it on the
/// same line; start times never go backwards, as the highlight needs.
pub(super) fn word_line(start_ms: u64, end_ms: Option<u64>, mut lead: Vec<Piece>, backing: Vec<Piece>) -> Option<LyricLine> {
    if let (Some((_, last)), false) = (lead.last_mut(), backing.is_empty()) {
        if !last.ends_with(char::is_whitespace) {
            last.push(' ');
        }
    }
    lead.extend(backing);
    let mut latest = start_ms;
    for (at, _) in &mut lead {
        latest = latest.max(*at);
        *at = latest;
    }
    let (text, segments) = words::normalize(lead)?;
    let mut line = LyricLine::new(Duration::from_millis(start_ms), text);
    line.end = end_ms.filter(|&e| e > latest).map(Duration::from_millis);
    line.words = Some(segments);
    line.words_timed = true;
    Some(line)
}

/// Sorts the lines and splits them from their translations and romanization.
pub(super) fn assemble(mut timed: Vec<TimedLine>) -> (Vec<LyricLine>, Vec<SourceTranslation>, Option<Vec<String>>) {
    timed.sort_by_key(|l| l.line.start);
    let mut translations: Vec<SourceTranslation> = Vec::new();
    let mut romanization = vec![String::new(); timed.len()];
    let count = timed.len();
    let mut lines = Vec::with_capacity(count);
    for (i, entry) in timed.into_iter().enumerate() {
        for (lang, text) in entry.translations {
            let text = text.trim();
            // a "translation" equal to the line adds nothing
            if text.is_empty() || text == entry.line.text {
                continue;
            }
            let found = translations.iter().position(|t| t.lang == lang).unwrap_or_else(|| {
                translations.push(SourceTranslation { lang, lines: vec![String::new(); count] });
                translations.len() - 1
            });
            translations[found].lines[i] = text.to_string();
        }
        if let Some(text) = entry.romanization.map(|r| collapse(&r)).filter(|r| *r != entry.line.text) {
            romanization[i] = text;
        }
        lines.push(entry.line);
    }
    let romanization = romanization.iter().any(|r| !r.is_empty()).then_some(romanization);
    (lines, translations, romanization)
}

/// Single spaces, none at the ends.
pub(super) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(line: &LyricLine) -> Vec<(u128, &str)> {
        line.words.as_ref().unwrap().iter().map(|(t, s)| (t.as_millis(), s.as_str())).collect()
    }

    #[test]
    fn backing_vocals_follow_the_lead_in_order() {
        let lead = vec![(1_000, "Cold ".into()), (1_500, "rain".into())];
        let line = word_line(1_000, Some(2_500), lead, vec![(1_200, "(cold)".into())]).unwrap();
        assert_eq!(line.text, "Cold rain (cold)");
        assert_eq!(texts(&line), vec![(1_000, "Cold "), (1_500, "rain "), (1_500, "(cold)")]);
        assert_eq!(line.end, Some(Duration::from_millis(2_500)));
        assert!(word_line(0, None, vec![(0, "  ".into())], vec![]).is_none());
    }

    #[test]
    fn extras_stay_with_their_line_after_sorting() {
        let entry = |ms, text: &str, es: &str, roman: Option<&str>| TimedLine {
            line: LyricLine::new(Duration::from_millis(ms), text.into()),
            translations: vec![("es".into(), es.into())],
            romanization: roman.map(Into::into),
        };
        let (lines, translations, roman) =
            assemble(vec![entry(5_000, "散歩", "paseo", Some("san  po ")), entry(1_000, "La la", "La la", None)]);
        assert_eq!(lines[0].text, "La la");
        assert_eq!(translations, vec![SourceTranslation { lang: "es".into(), lines: vec!["".into(), "paseo".into()] }]);
        assert_eq!(roman, Some(vec!["".to_string(), "san po".to_string()]));
    }
}
