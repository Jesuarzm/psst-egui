//! KuGou: the undocumented endpoints of its players. Lyrics come as KRC, which times every
//! word and can carry a romanization and a Chinese translation; LRC is the fallback.
//! Search song → lyric candidates of that recording → download.

use std::{io::Read, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use futures::future::BoxFuture;
use serde::Deserialize;

use super::{
    http::{Http, MAX_BYTES},
    lrc::parse_lrc,
    matching::{artist_matches, duration_matches, title_matches},
    timed::{assemble, word_line, TimedLine},
    LyricLine, Lyrics, LyricsError, LyricsProvider, LyricsSource, TrackMeta,
};

const SONGS_URL: &str = "https://mobileservice.kugou.com/api/v3/search/song";
const CANDIDATES_URL: &str = "https://lyrics.kugou.com/search";
const DOWNLOAD_URL: &str = "https://lyrics.kugou.com/download";

pub(super) struct Kugou;

#[derive(Deserialize)]
struct Songs {
    #[serde(default)]
    data: Option<SongsData>,
}

#[derive(Deserialize)]
struct SongsData {
    #[serde(default)]
    info: Vec<Song>,
}

#[derive(Deserialize)]
struct Song {
    #[serde(default)]
    songname: String,
    #[serde(default)]
    singername: String,
    hash: String,
    /// seconds
    #[serde(default)]
    duration: u64,
}

#[derive(Deserialize)]
struct Candidates {
    #[serde(default)]
    candidates: Vec<Candidate>,
}

#[derive(Deserialize)]
struct Candidate {
    id: String,
    accesskey: String,
    #[serde(default)]
    song: String,
    #[serde(default)]
    singer: String,
    /// ms; 0 when unknown
    #[serde(default)]
    duration: u64,
}

#[derive(Deserialize)]
struct Download {
    #[serde(default)]
    content: String,
}

impl LyricsProvider for Kugou {
    fn source(&self) -> LyricsSource {
        LyricsSource::Kugou
    }

    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>> {
        Box::pin(fetch(track))
    }
}

async fn fetch(track: &TrackMeta) -> Result<Lyrics, LyricsError> {
    let http = Http::new(LyricsSource::Kugou);
    let keyword = format!("{} {}", track.title, track.artist);
    let query = [("version", "9108".to_string()), ("plat", "0".into()), ("pagesize", "8".into()), ("showtype", "0".into()), ("keyword", keyword.clone())];
    let songs: Songs = http.get(SONGS_URL, &query).await?;
    let song = songs
        .data
        .map(|d| d.info)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| same_recording(track, &s.songname, &s.singername, Duration::from_secs(s.duration)))
        .min_by_key(|s| Duration::from_secs(s.duration).abs_diff(track.duration));

    let mut candidate = None;
    if let Some(song) = song {
        candidate = find_candidate(&http, track, ("hash", song.hash)).await?;
    }
    if candidate.is_none() {
        candidate = find_candidate(&http, track, ("keyword", keyword)).await?;
    }
    let candidate = candidate.ok_or(LyricsError::NotFound)?;

    let parsed = match download(&http, &candidate, "krc").await.map(|data| decrypt_krc(&data)) {
        Ok(Some(text)) => parse_krc(&text),
        Ok(None) | Err(LyricsError::NotFound) => Vec::new(),
        Err(e) => return Err(e),
    };
    let entries = if parsed.is_empty() {
        let data = download(&http, &candidate, "lrc").await?;
        let lines = parse_lrc(&unescape(&String::from_utf8_lossy(&data)));
        lines.into_iter().map(|line| TimedLine { line, translations: Vec::new(), romanization: None }).collect()
    } else {
        parsed
    };
    let lyrics = build(entries)?;
    Ok(Lyrics { recording: (candidate.duration > 0).then(|| Duration::from_millis(candidate.duration)), ..lyrics })
}

fn same_recording(track: &TrackMeta, title: &str, singers: &str, duration: Duration) -> bool {
    title_matches(&track.title, title) && artist_matches(&track.artist, singers) && duration_matches(duration, track.duration)
}

async fn find_candidate(http: &Http, track: &TrackMeta, by: (&str, String)) -> Result<Option<Candidate>, LyricsError> {
    let length = track.duration.as_millis().to_string();
    let query = [("ver", "1".to_string()), ("man", "yes".into()), ("client", "pc".into()), ("duration", length), by];
    let found: Candidates = http.get(CANDIDATES_URL, &query).await?;
    Ok(found
        .candidates
        .into_iter()
        .filter(|c| {
            let length = if c.duration > 0 { Duration::from_millis(c.duration) } else { track.duration };
            same_recording(track, &c.song, &c.singer, length)
        })
        // uploads for the same song: the closest in length, then KuGou's own order
        .min_by_key(|c| Duration::from_millis(c.duration).abs_diff(track.duration).as_secs()))
}

async fn download(http: &Http, candidate: &Candidate, format: &str) -> Result<Vec<u8>, LyricsError> {
    let query = [
        ("ver", "1".to_string()),
        ("client", "pc".into()),
        ("charset", "utf8".into()),
        ("fmt", format.into()),
        ("id", candidate.id.clone()),
        ("accesskey", candidate.accesskey.clone()),
    ];
    let file: Download = http.get(DOWNLOAD_URL, &query).await?;
    STANDARD.decode(file.content.trim()).map_err(|e| LyricsError::Failed(e.to_string()))
}

const KRC_MAGIC: &[u8] = b"krc1";
/// Fixed key of the format: the same in every KRC file.
const KRC_KEY: [u8; 16] = [0x40, 0x47, 0x61, 0x77, 0x5e, 0x32, 0x74, 0x47, 0x51, 0x36, 0x31, 0x2d, 0xce, 0xd2, 0x6e, 0x69];

/// KRC is a magic number, then zlib data XORed with the key.
fn decrypt_krc(data: &[u8]) -> Option<String> {
    let packed: Vec<u8> = data.strip_prefix(KRC_MAGIC)?.iter().zip(KRC_KEY.iter().cycle()).map(|(b, k)| b ^ k).collect();
    let mut text = Vec::new();
    flate2::read::ZlibDecoder::new(packed.as_slice()).take(MAX_BYTES as u64).read_to_end(&mut text).ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

/// The base64 JSON in `[language:…]`. Entries follow the timed lines one to one.
#[derive(Deserialize, Default)]
struct KrcLanguage {
    #[serde(default)]
    content: Vec<KrcExtra>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KrcExtra {
    /// 0 = romanization by syllable, 1 = translation
    #[serde(rename = "type")]
    kind: u8,
    #[serde(default)]
    lyric_content: Vec<Vec<String>>,
}

fn two_numbers(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.split(',');
    Some((parts.next()?.trim().parse().ok()?, parts.next()?.trim().parse().ok()?))
}

/// `[start,length]<offset,length,0>word<offset,length,0>word`, in ms, offsets from the line start.
fn parse_krc(text: &str) -> Vec<TimedLine> {
    let mut extras = KrcLanguage::default();
    // every timed line counts for the extras, even the ones without text
    let mut lines: Vec<Option<LyricLine>> = Vec::new();
    for raw in text.lines() {
        let Some((tag, rest)) = raw.trim().trim_start_matches('\u{feff}').strip_prefix('[').and_then(|r| r.split_once(']')) else { continue };
        if let Some(encoded) = tag.strip_prefix("language:") {
            let decoded = STANDARD.decode(encoded.trim()).ok().and_then(|json| serde_json::from_slice(&json).ok());
            extras = decoded.unwrap_or_default();
            continue;
        }
        let Some((start, length)) = two_numbers(tag) else { continue };
        let mut words = Vec::new();
        for piece in rest.split('<').skip(1) {
            match piece.split_once('>').and_then(|(times, word)| Some((two_numbers(times)?.0, word))) {
                Some((offset, word)) => words.push((start.saturating_add(offset), unescape(word))),
                // a '<' that is part of the text
                None => {
                    if let Some((_, last)) = words.last_mut() {
                        last.push('<');
                        last.push_str(piece);
                    }
                }
            }
        }
        lines.push(word_line(start, Some(start.saturating_add(length)), words, Vec::new()));
    }
    let extra = |kind: u8, i: usize| {
        let content = extras.content.iter().find(|c| c.kind == kind && c.lyric_content.len() == lines.len())?;
        let text = unescape(&content.lyric_content[i].concat());
        (!text.trim().is_empty()).then_some(text)
    };
    let texts: Vec<_> = (0..lines.len()).map(|i| (extra(0, i), extra(1, i))).collect();
    lines
        .into_iter()
        .zip(texts)
        .filter_map(|(line, (romanization, translation))| {
            Some(TimedLine { line: line?, translations: translation.map(|t| ("zh".to_string(), t)).into_iter().collect(), romanization })
        })
        .collect()
}

/// Both formats come with HTML entities.
fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    [("&apos;", "'"), ("&#39;", "'"), ("&quot;", "\""), ("&nbsp;", " "), ("&lt;", "<"), ("&gt;", ">"), ("&amp;", "&")]
        .iter()
        .fold(text.to_string(), |t, (entity, plain)| t.replace(entity, plain))
}

/// KuGou opens with a "title - artist" line and credits such as "Lyrics by：…".
fn is_header(text: &str, first: bool) -> bool {
    first && text.contains(" - ") || text.contains('：') || text.split_once(':').is_some_and(|(role, _)| role.split_whitespace().count() <= 3)
}

fn build(mut entries: Vec<TimedLine>) -> Result<Lyrics, LyricsError> {
    entries.sort_by_key(|e| e.line.start);
    // "instrumental, please enjoy"
    if entries.iter().any(|e| e.line.text.contains("纯音乐")) {
        return Ok(Lyrics { instrumental: true, ..Lyrics::empty(LyricsSource::Kugou) });
    }
    let headers = entries.iter().enumerate().take_while(|(i, e)| is_header(&e.line.text, *i == 0)).count();
    let (lines, translations, romanization) = assemble(entries.split_off(headers));
    Lyrics { lines, synced: true, translations, romanization, ..Lyrics::empty(LyricsSource::Kugou) }.or_not_found()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{super::SyncLevel, *};

    fn encrypt(text: &str) -> Vec<u8> {
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(text.as_bytes()).unwrap();
        let packed = zlib.finish().unwrap();
        KRC_MAGIC.iter().copied().chain(packed.iter().zip(KRC_KEY.iter().cycle()).map(|(b, k)| b ^ k)).collect()
    }

    fn sample() -> String {
        let language = serde_json::json!({"version": 1, "content": [
            {"type": 0, "language": 0, "lyricContent": [["x"], ["x"], ["ka ", "mi "], [""], ["fu ", "ne"]]},
            {"type": 1, "language": 0, "lyricContent": [["x"], ["x"], ["纸"], [""], ["船"]]}]});
        format!(
            "[id:$00000000]\n[ti:Invented]\n[language:{}]\n[0,500]<0,500,0>Invented - Nobody\n[600,300]<0,300,0>Lyrics by：Nobody\n\
             [1000,900]<0,400,0>か<400,500,0>み\n[2500,100]\n[3000,1200]<0,600,0>It&apos;s <700,500,0>a boat\n",
            STANDARD.encode(language.to_string())
        )
    }

    #[test]
    fn krc_words_extras_and_headers() {
        let text = decrypt_krc(&encrypt(&sample())).unwrap();
        let l = build(parse_krc(&text)).unwrap();
        assert_eq!(l.sync_level(), SyncLevel::Word);
        assert_eq!(l.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), vec!["かみ", "It's a boat"]);
        let words = l.lines[1].words.as_ref().unwrap();
        assert_eq!(words[1], (Duration::from_millis(3_700), "a boat".to_string()));
        assert_eq!(l.lines[1].end, Some(Duration::from_millis(4_200)));
        // aligned although a timed line had no text and two were headers
        assert_eq!(l.romanization, Some(vec!["ka mi".into(), "fu ne".into()]));
        assert_eq!(l.translations[0].lang, "zh");
        assert_eq!(l.translations[0].lines, vec!["纸", "船"]);
    }

    #[test]
    fn broken_krc() {
        assert!(decrypt_krc(b"nope").is_none());
        assert!(decrypt_krc(b"krc1garbage").is_none());
        assert!(parse_krc("[language:%%%]\n[oops]\n[12]x\n").is_empty());
        // extras that don't line up are dropped
        let language = STANDARD.encode(r#"{"content":[{"type":1,"lyricContent":[["a"],["b"]]}]}"#);
        let lines = parse_krc(&format!("[language:{language}]\n[0,100]<0,100,0>One"));
        assert!(lines[0].translations.is_empty());
    }

    #[test]
    fn instrumental_and_empty() {
        assert!(build(parse_krc("[0,900]<0,900,0>纯音乐，请欣赏")).unwrap().instrumental);
        assert!(matches!(build(parse_krc("[0,900]<0,900,0>Invented - Nobody")), Err(LyricsError::NotFound)));
    }

    #[test]
    fn picks_the_same_recording() {
        let track = TrackMeta {
            uri: String::new(),
            title: "Paper Harbor".into(),
            artist: "The Inventeds".into(),
            album: String::new(),
            duration: Duration::from_secs(200),
            isrc: None,
        };
        let secs = Duration::from_secs;
        assert!(same_recording(&track, "Paper Harbor", "Guest、The Inventeds", secs(202)));
        assert!(!same_recording(&track, "Paper Harbor (Live)", "The Inventeds", secs(200)));
        assert!(!same_recording(&track, "Paper Harbor", "The Inventeds", secs(240)));
        assert!(!same_recording(&track, "Paper Harbor", "Cover Band", secs(200)));
    }
}
