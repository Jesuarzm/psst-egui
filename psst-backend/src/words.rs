//! Word-level timing for karaoke-style lyrics: parsing per-word marks from the sources,
//! estimating them when a source only times whole lines, and the playback progress
//! within a line. Segments always partition the line text: their texts concatenated
//! give back the line exactly, so a character count maps straight onto the layout.

use std::time::Duration;

/// Longest an estimated word may take per character, so a short line before an
/// instrumental break doesn't crawl until the next line.
pub const EST_MAX_PER_CHAR: Duration = Duration::from_millis(400);
/// Longest an estimated line may take in total.
pub const EST_MAX_LINE: Duration = Duration::from_secs(8);

/// A segment of a line (word, syllable or CJK character) and when it starts.
pub type Segment = (Duration, String);

/// Scripts written without spaces between words: each character is its own segment.
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF   // hiragana, katakana
        | 0x3400..=0x4DBF // CJK extension A
        | 0x4E00..=0x9FFF // CJK unified ideographs
        | 0xF900..=0xFAFF // compatibility ideographs
        | 0x31F0..=0x31FF // katakana phonetic extensions
        | 0xFF66..=0xFF9F // halfwidth katakana
        | 0x20000..=0x2FA1F)
}

/// Punctuation that belongs to the preceding segment instead of starting one.
fn is_trailing_punct(c: char) -> bool {
    matches!(c as u32, 0x3000..=0x303F | 0xFF00..=0xFF65) || c.is_ascii_punctuation() && !matches!(c, '(' | '[' | '{' | '"' | '¿' | '¡')
}

/// Splits a line into segments: words with their trailing spaces and punctuation, and
/// single characters for CJK. Leading spaces go with the first segment.
pub fn split_segments(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    // whether `current` already holds a visible character
    let mut has_body = false;
    // spaces seen after the body: the next visible character starts a new segment
    let mut after_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            current.push(c);
            after_space = has_body;
            continue;
        }
        let starts_new = has_body && (after_space || is_cjk(c) || current.chars().last().is_some_and(is_cjk)) && !is_trailing_punct(c);
        if starts_new {
            out.push(std::mem::take(&mut current));
        }
        current.push(c);
        has_body = true;
        after_space = false;
    }
    if !current.is_empty() {
        match out.last_mut() {
            // only spaces left: they belong to the previous segment
            Some(last) if !has_body => last.push_str(&current),
            _ => out.push(current),
        }
    }
    out
}

fn visible_chars(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

/// Estimated segments for a line that only has a start time, spread by visible length
/// between `start` and `limit` (the next line, or the line end when known), capped by
/// [`EST_MAX_PER_CHAR`] and [`EST_MAX_LINE`]. Returns the segments and when the last one ends.
pub fn estimate(text: &str, start: Duration, limit: Option<Duration>) -> (Vec<Segment>, Duration) {
    let parts = split_segments(text);
    let weights: Vec<usize> = parts.iter().map(|p| visible_chars(p).max(1)).collect();
    let total: usize = weights.iter().sum();
    let mut span = (EST_MAX_PER_CHAR * total.max(1) as u32).min(EST_MAX_LINE);
    if let Some(limit) = limit {
        span = span.min(limit.saturating_sub(start));
    }
    let mut done = 0usize;
    let segments = parts
        .into_iter()
        .zip(&weights)
        .map(|(part, &w)| {
            let at = start + span.mul_f64(done as f64 / total.max(1) as f64);
            done += w;
            (at, part)
        })
        .collect();
    (segments, start + span)
}

/// When a line with real segment times ends if the source doesn't say: the last segment
/// gets its length-based share, bounded by the next line.
pub fn end_for_timed(segments: &[Segment], limit: Option<Duration>) -> Option<Duration> {
    let (last_start, last_text) = segments.last()?;
    let own = (EST_MAX_PER_CHAR * visible_chars(last_text).max(1) as u32).min(Duration::from_secs(2));
    let end = *last_start + own;
    Some(limit.map_or(end, |l| end.min(l.max(*last_start))))
}

/// Progress through a line at `position`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// characters of the segments that have started (whole-word highlighting)
    pub started_chars: usize,
    /// characters sung so far, interpolated inside the current segment (sweep)
    pub sung_chars: f32,
    /// characters in the whole line
    pub total_chars: usize,
}

impl Progress {
    pub fn finished(&self) -> bool {
        self.sung_chars >= self.total_chars as f32
    }
}

pub fn progress(segments: &[Segment], end: Duration, position: Duration) -> Progress {
    let total_chars = segments.iter().map(|(_, t)| t.chars().count()).sum();
    let mut started_chars = 0;
    let mut sung_chars = 0.0;
    for (i, (start, text)) in segments.iter().enumerate() {
        if position < *start {
            break;
        }
        let len = text.chars().count();
        started_chars += len;
        let next = segments.get(i + 1).map_or(end, |(t, _)| *t).max(*start);
        let length = next.saturating_sub(*start);
        let frac = if length.is_zero() { 1.0 } else { ((position - *start).as_secs_f32() / length.as_secs_f32()).min(1.0) };
        sung_chars = (started_chars - len) as f32 + frac * len as f32;
    }
    Progress { started_chars, sung_chars, total_chars }
}

/// Builds segments from `(start_ms, text)` pieces: drops empty pieces and trims the
/// outer whitespace of the line, returning the clean text and its segments.
pub fn normalize(pieces: Vec<(u64, String)>) -> Option<(String, Vec<Segment>)> {
    let mut pieces: Vec<(u64, String)> = pieces.into_iter().filter(|(_, t)| !t.is_empty()).collect();
    if let Some((_, first)) = pieces.first_mut() {
        *first = first.trim_start().to_string();
    }
    if let Some((_, last)) = pieces.last_mut() {
        *last = last.trim_end().to_string();
    }
    pieces.retain(|(_, t)| !t.is_empty());
    if pieces.is_empty() {
        return None;
    }
    let text: String = pieces.iter().map(|(_, t)| t.as_str()).collect();
    let segments = pieces.into_iter().map(|(ms, t)| (Duration::from_millis(ms), t)).collect();
    Some((text, segments))
}

/// Enhanced LRC word marks: `text <mm:ss.xx>word <mm:ss.xx>word <mm:ss.xx>`. Text before
/// the first mark starts at `line_ms`; a final mark with nothing after it is the line end.
/// Returns `None` when the line has no word marks.
pub fn parse_lrc_words(rest: &str, line_ms: u64, parse_time: impl Fn(&str) -> Option<u64>) -> Option<(String, Vec<(u64, String)>, Option<u64>)> {
    if !rest.contains('<') {
        return None;
    }
    let mut pieces: Vec<(u64, String)> = Vec::new();
    let mut at = line_ms;
    let mut text = String::new();
    let mut end = None;
    let mut found = false;
    let mut chars = rest;
    while let Some(open) = chars.find('<') {
        let Some(close) = chars[open..].find('>') else { break };
        let tag = &chars[open + 1..open + close];
        let Some(ms) = parse_time(tag) else {
            // not a time mark: keep it as text
            text.push_str(&chars[..open + close + 1]);
            chars = &chars[open + close + 1..];
            continue;
        };
        text.push_str(&chars[..open]);
        pieces.push((at, std::mem::take(&mut text)));
        at = ms;
        found = true;
        chars = &chars[open + close + 1..];
    }
    text.push_str(chars);
    if text.trim().is_empty() {
        end = found.then_some(at);
    } else {
        pieces.push((at, text));
    }
    if !found {
        return None;
    }
    let pieces: Vec<(u64, String)> = pieces.into_iter().filter(|(_, t)| !t.is_empty()).collect();
    let clean: String = pieces.iter().map(|(_, t)| t.as_str()).collect();
    Some((clean, pieces, end))
}

/// Spotify `syllables` of a `SYLLABLE_SYNCED` line, mapped onto the line text. Accepts a
/// start time (`startTimeMs`, string or number) plus either a character count (`numChars`)
/// or the syllable text (`chars`, `text` or `words`). Times lower than the line start are
/// taken as offsets from it. `None` when the shape doesn't fit the text.
pub fn spotify_syllables(text: &str, line_ms: u64, syllables: &[serde_json::Value]) -> Option<Vec<Segment>> {
    let num = |v: &serde_json::Value| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok());
    let mut raw: Vec<(u64, Option<usize>, Option<String>)> = Vec::new();
    for s in syllables {
        let start = num(s.get("startTimeMs")?)?;
        let count = s.get("numChars").and_then(num).map(|n| n as usize);
        let piece = ["chars", "text", "words"].iter().find_map(|k| s.get(*k)?.as_str().map(str::to_string));
        if count.is_none() && piece.is_none() {
            return None;
        }
        raw.push((start, count, piece));
    }
    if raw.is_empty() {
        return None;
    }
    let relative = line_ms > 0 && raw.iter().all(|(t, ..)| *t < line_ms);
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    let mut pieces: Vec<(u64, String)> = Vec::new();
    for (start, count, piece) in raw {
        // spaces before a syllable stay with the previous one
        let ws_start = pos;
        while pos < chars.len() && chars[pos].is_whitespace() {
            pos += 1;
        }
        if let Some((_, prev)) = pieces.last_mut() {
            prev.extend(&chars[ws_start..pos]);
        } else {
            pos = ws_start;
        }
        let len = match (count, piece) {
            (Some(n), _) => n,
            (None, Some(p)) => {
                let p: Vec<char> = p.chars().collect();
                let skip = if pieces.is_empty() { chars[pos..].iter().take_while(|c| c.is_whitespace()).count() } else { 0 };
                if chars.get(pos + skip..pos + skip + p.len())? != p.as_slice() {
                    return None;
                }
                skip + p.len()
            }
            (None, None) => return None,
        };
        let piece: String = chars.get(pos..pos + len)?.iter().collect();
        pos += len;
        let at = if relative { line_ms + start } else { start };
        pieces.push((at, piece));
    }
    if let Some((_, last)) = pieces.last_mut() {
        last.extend(&chars[pos..]);
    }
    let segments: Vec<Segment> = pieces.into_iter().map(|(ms, t)| (Duration::from_millis(ms), t)).collect();
    let rebuilt: String = segments.iter().map(|(_, t)| t.as_str()).collect();
    (rebuilt == text).then_some(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    fn texts(segments: &[Segment]) -> Vec<&str> {
        segments.iter().map(|(_, t)| t.as_str()).collect()
    }

    #[test]
    fn segments_partition_latin_text() {
        let line = "  The baker opens, early today ";
        let parts = split_segments(line);
        assert_eq!(parts, vec!["  The ", "baker ", "opens, ", "early ", "today "]);
        assert_eq!(parts.concat(), line);
        assert!(split_segments("").is_empty());
        assert_eq!(split_segments("   "), vec!["   "]);
    }

    #[test]
    fn segments_split_cjk_per_character() {
        let line = "今日は晴れ、散歩に行く";
        let parts = split_segments(line);
        assert_eq!(parts, vec!["今", "日", "は", "晴", "れ、", "散", "歩", "に", "行", "く"]);
        assert_eq!(parts.concat(), line);
        // mixed: latin words keep together, CJK splits
        assert_eq!(split_segments("hello 世界 ok"), vec!["hello ", "世", "界 ", "ok"]);
    }

    #[test]
    fn estimate_spreads_by_length_until_next_line() {
        // 4 + 4 visible chars, 4 s until the next line, cap 8 * 0.4 = 3.2 s
        let (segs, end) = estimate("aaaa bbbb", ms(10_000), Some(ms(14_000)));
        assert_eq!(texts(&segs), vec!["aaaa ", "bbbb"]);
        assert_eq!(segs[0].0, ms(10_000));
        assert_eq!(segs[1].0, ms(11_600));
        assert_eq!(end, ms(13_200));
    }

    #[test]
    fn estimate_caps_short_lines_before_long_breaks() {
        // a two-letter line followed by a 30 s break ends after 0.8 s
        let (segs, end) = estimate("oh", ms(5_000), Some(ms(35_000)));
        assert_eq!(segs.len(), 1);
        assert_eq!(end, ms(5_800));
        // a long line is capped at EST_MAX_LINE
        let long = "word ".repeat(30);
        let (_, end) = estimate(long.trim(), ms(0), None);
        assert_eq!(end, EST_MAX_LINE);
        // the next line comes first
        let (_, end) = estimate("a much longer line of words", ms(1_000), Some(ms(2_000)));
        assert_eq!(end, ms(2_000));
    }

    #[test]
    fn estimate_handles_empty_and_overlapping_lines() {
        let (segs, end) = estimate("", ms(1_000), Some(ms(2_000)));
        assert!(segs.is_empty());
        assert!(end >= ms(1_000));
        // next line starts before this one (bad data): zero span, no panic
        let (segs, end) = estimate("two words", ms(5_000), Some(ms(4_000)));
        assert!(segs.iter().all(|(t, _)| *t == ms(5_000)));
        assert_eq!(end, ms(5_000));
    }

    #[test]
    fn progress_whole_words_and_sweep() {
        let segs = vec![(ms(1_000), "ab ".to_string()), (ms(2_000), "cd".to_string())];
        let end = ms(3_000);
        let p = progress(&segs, end, ms(500));
        assert_eq!((p.started_chars, p.sung_chars), (0, 0.0));
        let p = progress(&segs, end, ms(1_500));
        assert_eq!(p.started_chars, 3);
        assert!((p.sung_chars - 1.5).abs() < 1e-4);
        let p = progress(&segs, end, ms(2_500));
        assert_eq!(p.started_chars, 5);
        assert!((p.sung_chars - 4.0).abs() < 1e-4);
        let p = progress(&segs, end, ms(9_000));
        assert!(p.finished());
        assert_eq!(p.total_chars, 5);
        // empty line, and a segment with zero length
        assert_eq!(progress(&[], end, ms(1)).total_chars, 0);
        let same = vec![(ms(1_000), "x".to_string()), (ms(1_000), "y".to_string())];
        assert!(progress(&same, ms(1_000), ms(1_000)).finished());
    }

    #[test]
    fn lrc_word_marks() {
        let parse = |t: &str| {
            let (m, s) = t.split_once(':')?;
            let (s, f) = s.split_once('.')?;
            Some(m.parse::<u64>().ok()? * 60_000 + s.parse::<u64>().ok()? * 1000 + f.parse::<u64>().ok()? * 10)
        };
        let (text, pieces, end) = parse_lrc_words("<00:01.00>The <00:01.50>river <00:02.20>bends<00:03.00>", 1_000, parse).unwrap();
        assert_eq!(text, "The river bends");
        assert_eq!(pieces, vec![(1_000, "The ".into()), (1_500, "river ".into()), (2_200, "bends".into())]);
        assert_eq!(end, Some(3_000));
        // text before the first mark starts with the line, no end mark
        let (text, pieces, end) = parse_lrc_words("Slow <00:05.00>steps", 4_000, parse).unwrap();
        assert_eq!(text, "Slow steps");
        assert_eq!(pieces[0], (4_000, "Slow ".into()));
        assert_eq!(end, None);
        // no marks, or angle brackets that aren't times
        assert!(parse_lrc_words("plain line", 0, parse).is_none());
        assert!(parse_lrc_words("a <b> c", 0, parse).is_none());
    }

    #[test]
    fn spotify_syllables_by_count_and_text() {
        let json: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"startTimeMs":"1000","numChars":"3"},{"startTimeMs":"1400","numChars":4},{"startTimeMs":"1900","numChars":"5"}]"#,
        )
        .unwrap();
        let segs = spotify_syllables("Sun rise again", 1_000, &json).unwrap();
        assert_eq!(texts(&segs), vec!["Sun ", "rise ", "again"]);
        assert_eq!(segs[2].0, ms(1_900));
        // relative times and explicit text
        let json: Vec<serde_json::Value> =
            serde_json::from_str(r#"[{"startTimeMs":0,"chars":"Sun"},{"startTimeMs":"450","chars":"rise"}]"#).unwrap();
        let segs = spotify_syllables("Sun rise", 20_000, &json).unwrap();
        assert_eq!(segs, vec![(ms(20_000), "Sun ".into()), (ms(20_450), "rise".into())]);
        // text that doesn't match, or an unknown shape
        let bad: Vec<serde_json::Value> = serde_json::from_str(r#"[{"startTimeMs":"0","chars":"Moon"}]"#).unwrap();
        assert!(spotify_syllables("Sun rise", 0, &bad).is_none());
        let odd: Vec<serde_json::Value> = serde_json::from_str(r#"[{"time":"0"}]"#).unwrap();
        assert!(spotify_syllables("Sun rise", 0, &odd).is_none());
        let too_long: Vec<serde_json::Value> = serde_json::from_str(r#"[{"startTimeMs":"0","numChars":"50"}]"#).unwrap();
        assert!(spotify_syllables("Sun", 0, &too_long).is_none());
    }

    #[test]
    fn normalize_trims_outer_space() {
        let (text, segs) = normalize(vec![(0, " a ".into()), (10, "".into()), (20, "b  ".into())]).unwrap();
        assert_eq!(text, "a b");
        assert_eq!(texts(&segs), vec!["a ", "b"]);
        assert!(normalize(vec![(0, "  ".into())]).is_none());
    }
}
