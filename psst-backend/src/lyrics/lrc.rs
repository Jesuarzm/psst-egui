//! LRC and enhanced LRC (word marks).

use std::time::Duration;

use super::LyricLine;
use crate::words;

/// Una marca `[mm:ss]`, `[mm:ss.xx]` o `[mm:ss.xxx]`, en milisegundos.
pub(super) fn parse_lrc_time(tag: &str) -> Option<u64> {
    let (min, rest) = tag.split_once(':')?;
    let min: u64 = min.trim().parse().ok()?;
    let (sec, frac) = match rest.split_once(['.', ':']) {
        Some((s, f)) => (s, f),
        None => (rest, ""),
    };
    let sec: u64 = sec.trim().parse().ok()?;
    if sec >= 60 {
        return None;
    }
    let frac_ms = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(3).collect();
        let value: u64 = digits.parse().ok()?;
        value * 10u64.pow(3 - digits.len() as u32)
    };
    Some(min * 60_000 + sec * 1000 + frac_ms)
}

/// Letra en formato LRC: una línea puede tener varias marcas de tiempo
/// (se repite en cada una); `[offset:±ms]` corre todas las marcas. Enhanced LRC word
/// marks (`<mm:ss.xx>word`) become timed words.
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut offset: i64 = 0;
    // (start, text, word pieces, end) in ms, before the offset
    let mut out: Vec<(u64, String, Option<Vec<(u64, String)>>, Option<u64>)> = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut times = Vec::new();
        while let Some(stripped) = rest.strip_prefix('[') {
            let Some(end) = stripped.find(']') else { break };
            let tag = &stripped[..end];
            if let Some(ms) = parse_lrc_time(tag) {
                times.push(ms);
            } else if let Some(value) = tag.strip_prefix("offset:") {
                offset = value.trim().parse().unwrap_or(0);
            }
            rest = stripped[end + 1..].trim_start();
        }
        let Some(&first) = times.first() else { continue };
        let marked = words::parse_lrc_words(rest, first, parse_lrc_time);
        for ms in times {
            match &marked {
                // a line repeated at several times: its word marks move with each repeat
                Some((clean, pieces, end)) => {
                    let shift = |t: u64| (t + ms).saturating_sub(first);
                    let pieces = pieces.iter().map(|(t, w)| (shift(*t), w.clone())).collect();
                    out.push((ms, clean.trim_end().to_string(), Some(pieces), end.map(shift)));
                }
                None => out.push((ms, rest.trim_end().to_string(), None, None)),
            }
        }
    }
    out.sort_by_key(|(ms, ..)| *ms);
    // offset positivo = la letra sale antes
    let apply = |ms: u64| (ms as i64 - offset).max(0) as u64;
    out.into_iter()
        .map(|(ms, text, pieces, end)| {
            let mut line = LyricLine::new(Duration::from_millis(apply(ms)), text);
            let normalized = pieces.and_then(|p| words::normalize(p.into_iter().map(|(t, w)| (apply(t), w)).collect()));
            if let Some((clean, segments)) = normalized {
                line.text = clean;
                line.words = Some(segments);
                line.words_timed = true;
                line.end = end.map(|e| Duration::from_millis(apply(e))).filter(|&e| e > line.start);
            }
            line
        })
        .collect()
}
