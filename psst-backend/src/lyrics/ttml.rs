//! TTML lyrics as Apple Music writes them: a `<p>` per line, `<span>`s per word or syllable,
//! `x-bg` for backing vocals, and translations / romanization either in the header (by line
//! key) or as spans inside the line.

use std::{collections::HashMap, time::Duration};

use roxmltree::{Document, Node};

use super::{
    timed::{assemble, collapse, word_line, Piece, TimedLine},
    LyricLine, SourceTranslation,
};

pub(super) struct Ttml {
    pub lines: Vec<LyricLine>,
    pub synced: bool,
    pub translations: Vec<SourceTranslation>,
    pub romanization: Option<Vec<String>>,
    /// `dur` of the body: the length of the recording
    pub duration: Option<Duration>,
}

/// Attribute by local name: files disagree on prefixes.
fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes().find(|a| a.name() == name).map(|a| a.value())
}

/// `1:02.345`, `62.345`, `01:01:02.345`, `62.3s` or `1500ms`, in milliseconds.
pub(super) fn parse_time(value: &str) -> Option<u64> {
    let value = value.trim();
    let (number, scale) = if let Some(v) = value.strip_suffix("ms") {
        (v, 1.0)
    } else {
        (value.strip_suffix('s').unwrap_or(value), 1000.0)
    };
    let mut total = 0.0;
    for part in number.split(':') {
        let part: f64 = part.parse().ok()?;
        if !part.is_finite() || part < 0.0 {
            return None;
        }
        total = total * 60.0 + part;
    }
    Some((total * scale).round() as u64)
}

fn all_text(node: Node) -> String {
    node.descendants().filter(|n| n.is_text()).filter_map(|n| n.text()).collect()
}

/// What one `<p>` holds, as it is walked.
#[derive(Default)]
struct Paragraph {
    /// `None` = text before the first timed span
    lead: Vec<(Option<u64>, String)>,
    backing: Vec<(Option<u64>, String)>,
    translations: Vec<(String, String)>,
    romanization: Option<String>,
}

impl Paragraph {
    fn untimed(&mut self, text: &str, backing: bool) {
        // any run of white space, line breaks included, is one space
        let mut clean = collapse(text);
        if clean.is_empty() && !text.is_empty() {
            clean.push(' ');
        } else {
            if text.starts_with(char::is_whitespace) {
                clean.insert(0, ' ');
            }
            if text.ends_with(char::is_whitespace) {
                clean.push(' ');
            }
        }
        let pieces = if backing { &mut self.backing } else { &mut self.lead };
        match pieces.last_mut() {
            Some((_, last)) => last.push_str(&clean),
            None if clean.trim().is_empty() => {}
            None => pieces.push((None, clean)),
        }
    }

    fn walk(&mut self, parent: Node, backing: bool) {
        for node in parent.children() {
            if let Some(text) = node.text().filter(|_| node.is_text()) {
                self.untimed(text, backing);
            } else if node.has_tag_name_local("br") {
                self.untimed(" ", backing);
            } else if node.is_element() {
                match attr(node, "role") {
                    Some("x-translation") => {
                        self.translations.push((attr(node, "lang").unwrap_or_default().to_string(), collapse(&all_text(node))));
                        continue;
                    }
                    Some("x-roman" | "x-transliteration") => {
                        self.romanization = Some(collapse(&all_text(node)));
                        continue;
                    }
                    Some("x-bg") => {
                        self.walk(node, true);
                        continue;
                    }
                    _ => {}
                }
                let begin = attr(node, "begin").and_then(parse_time);
                let nested = node.descendants().skip(1).any(|n| n.is_element());
                match begin {
                    Some(at) if !nested => {
                        let pieces = if backing { &mut self.backing } else { &mut self.lead };
                        pieces.push((Some(at), node.text().unwrap_or_default().to_string()));
                    }
                    _ => self.walk(node, backing),
                }
            }
        }
    }
}

trait LocalName {
    fn has_tag_name_local(&self, name: &str) -> bool;
}

impl LocalName for Node<'_, '_> {
    fn has_tag_name_local(&self, name: &str) -> bool {
        self.is_element() && self.tag_name().name() == name
    }
}

/// Header texts by line key: `<translation xml:lang="es"><text for="L1">…`.
fn header_texts(doc: &Document, tag: &str) -> HashMap<String, Vec<(String, String)>> {
    let mut out: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for group in doc.descendants().filter(|n| n.has_tag_name_local(tag)) {
        let lang = attr(group, "lang").unwrap_or_default();
        for text in group.children().filter(|n| n.has_tag_name_local("text")) {
            if let Some(key) = attr(text, "for") {
                out.entry(key.to_string()).or_default().push((lang.to_string(), collapse(&all_text(text))));
            }
        }
    }
    out
}

pub(super) fn parse(text: &str) -> Result<Ttml, String> {
    // roxmltree refuses DTDs, so no entity expansion
    let doc = Document::parse(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    let body = doc.descendants().find(|n| n.has_tag_name_local("body")).ok_or("TTML without a body")?;
    let mut translations = header_texts(&doc, "translation");
    let mut romanization = header_texts(&doc, "transliteration");

    let mut entries = Vec::new();
    let mut synced = attr(doc.root_element(), "timing") != Some("None");
    for p in body.descendants().filter(|n| n.has_tag_name_local("p")) {
        let mut content = Paragraph::default();
        content.walk(p, false);
        let (begin, end) = (attr(p, "begin").and_then(parse_time), attr(p, "end").and_then(parse_time));
        let first_word = content.lead.iter().chain(&content.backing).filter_map(|(t, _)| *t).min();
        let start = begin.or(first_word);
        let at = start.unwrap_or(0);
        let resolve = |pieces: Vec<(Option<u64>, String)>| -> Vec<Piece> { pieces.into_iter().map(|(t, s)| (t.unwrap_or(at), s)).collect() };
        let Some(mut line) = word_line(at, end, resolve(content.lead), resolve(content.backing)) else { continue };
        if first_word.is_none() {
            line.words = None;
            line.words_timed = false;
        }
        synced &= start.is_some();
        let key = attr(p, "key").unwrap_or_default();
        content.translations.extend(translations.remove(key).unwrap_or_default());
        let roman = content.romanization.or_else(|| romanization.remove(key)?.into_iter().next().map(|(_, t)| t));
        entries.push(TimedLine { line, translations: content.translations, romanization: roman });
    }
    if !synced {
        // one line without a time makes the whole text unsynced, in document order
        for entry in &mut entries {
            entry.line = LyricLine::new(Duration::ZERO, std::mem::take(&mut entry.line.text));
        }
    }
    let (lines, translations, romanization) = assemble(entries);
    Ok(Ttml {
        lines,
        synced,
        translations,
        romanization,
        duration: attr(body, "dur").and_then(parse_time).filter(|&d| d > 0).map(Duration::from_millis),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORDS: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata"
        xmlns:itunes="http://music.apple.com/lyric-ttml-internal" itunes:timing="Word" xml:lang="ja">
      <head><metadata><ttm:agent type="person" xml:id="v1"/>
        <iTunesMetadata xmlns="http://music.apple.com/lyric-ttml-internal">
          <translations><translation type="subtitle" xml:lang="es"><text for="L1">Un paseo</text><text for="L2">Barcos de papel</text></translation></translations>
          <transliterations><transliteration xml:lang="ja-Latn"><text for="L1"><span begin="1.0" end="1.5">san</span> <span begin="1.5" end="2">po</span></text></transliteration></transliterations>
        </iTunesMetadata></metadata></head>
      <body dur="3:20.500"><div begin="1.0" end="9.0">
        <p begin="1.0" end="2.0" itunes:key="L1" ttm:agent="v1"><span begin="1.0" end="1.5">散</span><span begin="1.5" end="2.0">歩</span></p>
        <p begin="0:05.000" end="0:08.000" itunes:key="L2" ttm:agent="v1"><span begin="5.0" end="5.4">Pa</span><span begin="5.4" end="5.8">per</span> <span begin="6.0" end="6.5">boats</span><span ttm:role="x-bg"><span begin="7.0" end="7.4">(slow</span> <span begin="7.4" end="8.0">tide)</span></span></p>
      </div></body></tt>"#;

    #[test]
    fn word_times_backing_and_header_extras() {
        let t = parse(WORDS).unwrap();
        assert!(t.synced);
        assert_eq!(t.duration, Some(Duration::from_millis(200_500)));
        assert_eq!(t.lines[1].text, "Paper boats (slow tide)");
        assert!(t.lines[1].words_timed);
        let words: Vec<_> = t.lines[1].words.as_ref().unwrap().iter().map(|(d, s)| (d.as_millis(), s.as_str())).collect();
        assert_eq!(words, vec![(5_000, "Pa"), (5_400, "per "), (6_000, "boats "), (7_000, "(slow "), (7_400, "tide)")]);
        assert_eq!(t.lines[1].end, Some(Duration::from_secs(8)));
        assert_eq!(t.translations, vec![SourceTranslation { lang: "es".into(), lines: vec!["Un paseo".into(), "Barcos de papel".into()] }]);
        assert_eq!(t.romanization, Some(vec!["san po".into(), String::new()]));
    }

    #[test]
    fn inline_extras_and_line_timing() {
        let t = parse(
            r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata"><body><div>
            <p begin="00:00:04.5" end="6s">Old   lamp<br/>glows &amp; hums<span ttm:role="x-translation" xml:lang="es">La lámpara vieja</span><span ttm:role="x-roman">old lamp x</span></p>
            <p begin="1500ms">First</p></div></body></tt>"#,
        )
        .unwrap();
        assert_eq!(t.lines.iter().map(|l| (l.start.as_millis(), l.text.as_str())).collect::<Vec<_>>(), vec![(1_500, "First"), (4_500, "Old lamp glows & hums")]);
        assert!(t.lines.iter().all(|l| !l.words_timed && l.words.is_none()));
        assert_eq!(t.translations[0].lines[1], "La lámpara vieja");
        assert_eq!(t.romanization.unwrap()[1], "old lamp x");
    }

    #[test]
    fn untimed_and_broken_files() {
        let t = parse(r#"<tt><body><div><p>Second hand</p><p>Third floor</p></div></body></tt>"#).unwrap();
        assert!(!t.synced && t.lines.len() == 2 && t.lines[0].text == "Second hand");
        assert!(parse("<tt><body>").is_err());
        assert!(parse("<tt/>").is_err());
        assert!(parse(r#"<!DOCTYPE t [<!ENTITY a "b">]><tt><body><p begin="1">&a;</p></body></tt>"#).is_err());
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("3:21.570"), Some(201_570));
        assert_eq!(parse_time("01:00:01"), Some(3_601_000));
        assert_eq!(parse_time("-3"), None);
        assert_eq!(parse_time("soon"), None);
    }
}
