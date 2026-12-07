//! Usa el endpoint interno `color-lyrics/v2` de spclient (no documentado), con la sesión de librería.

use std::{
    collections::HashSet,
    env,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use librespot_core::{error::ErrorKind, session::Session, spotify_id::SpotifyId};

use crate::words;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq)]
pub struct LyricLine {
    pub start: Duration,
    pub text: String,
    /// when the line is over: from the source (Spotify `endTimeMs`, a final LRC word mark)
    /// or, after [`fill_word_timing`], estimated
    pub end: Option<Duration>,
    /// words / syllables / CJK characters with their start; their texts concatenated are `text`
    pub words: Option<Vec<words::Segment>>,
    /// `true` when `words` came from the source, `false` when estimated from the line timing
    pub words_timed: bool,
}

impl LyricLine {
    pub fn new(start: Duration, text: String) -> Self {
        Self { start, text, end: None, words: None, words_timed: false }
    }

    /// Karaoke progress at `position`, once word timing is filled in.
    pub fn progress(&self, position: Duration) -> Option<words::Progress> {
        Some(words::progress(self.words.as_ref()?, self.end?, position))
    }
}

/// Completes word timing for synced lyrics: lines without source word marks get an
/// estimate between their start and the next line; every line with text gets an end.
pub fn fill_word_timing(lines: &mut [LyricLine]) {
    for i in 0..lines.len() {
        let next = lines.get(i + 1).map(|l| l.start).filter(|&s| s > lines[i].start);
        let line = &mut lines[i];
        if line.text.trim().is_empty() {
            line.words = None;
            continue;
        }
        match &line.words {
            Some(segments) if line.words_timed => {
                line.end = line.end.or_else(|| words::end_for_timed(segments, next));
            }
            _ => {
                let (segments, end) = words::estimate(&line.text, line.start, line.end.or(next));
                line.words = Some(segments);
                line.words_timed = false;
                line.end = Some(end);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum LyricsSource {
    Spotify,
    Lrclib,
}

impl LyricsSource {
    pub fn label(self) -> &'static str {
        match self {
            LyricsSource::Spotify => "Spotify",
            LyricsSource::Lrclib => "LRCLIB",
        }
    }
}

#[derive(Clone)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    /// `false`: todas las líneas sin marca de tiempo, se muestran completas.
    pub synced: bool,
    pub source: LyricsSource,
    /// pista instrumental según la fuente: sin líneas.
    pub instrumental: bool,
}

#[derive(Debug)]
pub enum LyricsError {
    NotFound,
    Temporary(String),
}

/// Lo que hace falta de la pista que suena para buscar su letra.
#[derive(Clone)]
pub struct TrackMeta {
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: Duration,
}

#[derive(Deserialize)]
struct LyricsResponse {
    lyrics: LyricsBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsBody {
    #[serde(default)]
    sync_type: Option<String>,
    lines: Vec<ApiLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiLine {
    start_time_ms: String,
    #[serde(default)]
    end_time_ms: Option<String>,
    words: String,
    /// only filled for `SYLLABLE_SYNCED`; kept loose, see `words::spotify_syllables`
    #[serde(default)]
    syllables: Vec<serde_json::Value>,
}

fn parse_spotify(bytes: &[u8]) -> Result<Lyrics, LyricsError> {
    let parsed: LyricsResponse =
        serde_json::from_slice(bytes).map_err(|e| LyricsError::Temporary(e.to_string()))?;
    let lines: Vec<LyricLine> = parsed
        .lyrics
        .lines
        .into_iter()
        .filter_map(|l| {
            let ms: u64 = l.start_time_ms.parse().ok()?;
            let mut line = LyricLine::new(Duration::from_millis(ms), l.words);
            line.end = l.end_time_ms.and_then(|e| e.parse::<u64>().ok()).filter(|&e| e > ms).map(Duration::from_millis);
            if !l.syllables.is_empty() {
                if let Some(segments) = words::spotify_syllables(&line.text, ms, &l.syllables) {
                    line.words = Some(segments);
                    line.words_timed = true;
                }
            }
            Some(line)
        })
        .collect();
    if lines.is_empty() {
        return Err(LyricsError::NotFound);
    }
    // con UNSYNCED todos los `startTimeMs` vienen en 0
    let synced = match parsed.lyrics.sync_type.as_deref() {
        Some("UNSYNCED") => false,
        Some(_) => true,
        None => lines.iter().any(|l| !l.start.is_zero()),
    };
    Ok(Lyrics { lines, synced, source: LyricsSource::Spotify, instrumental: false })
}

async fn fetch_spotify(session: &Session, id: &SpotifyId) -> Result<Lyrics, LyricsError> {
    let bytes = session.spclient().get_lyrics(id).await.map_err(|e| match e.kind {
        ErrorKind::NotFound => LyricsError::NotFound,
        _ => LyricsError::Temporary(e.to_string()),
    })?;
    parse_spotify(&bytes)
}

/// Esperas antes de cada reintento ante un error temporal.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

async fn fetch_spotify_with_retries(
    session: &Session,
    id: &SpotifyId,
    on_retry: &dyn Fn(),
) -> Result<Lyrics, LyricsError> {
    let mut result = fetch_spotify(session, id).await;
    for wait in RETRY_WAITS {
        if !matches!(result, Err(LyricsError::Temporary(_))) {
            break;
        }
        on_retry();
        tokio::time::sleep(wait).await;
        result = fetch_spotify(session, id).await;
    }
    result
}

// --- LRCLIB ----------------------------------------------------------------

static APP_VERSION: OnceLock<&'static str> = OnceLock::new();

/// Versión de la app para el User-Agent de LRCLIB (llamar al arrancar).
pub fn set_app_version(version: &'static str) {
    let _ = APP_VERSION.set(version);
}

fn user_agent() -> String {
    format!(
        "psst-egui/{} (https://github.com/Jesuarzm/psst-egui)",
        APP_VERSION.get().copied().unwrap_or("dev")
    )
}

const LRCLIB_URL: &str = "https://lrclib.net/api";
/// Diferencia de duración aceptada al elegir entre resultados de búsqueda.
const DURATION_TOLERANCE_SECS: f64 = 3.0;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibTrack {
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
}

/// Una marca `[mm:ss]`, `[mm:ss.xx]` o `[mm:ss.xxx]`, en milisegundos.
fn parse_lrc_time(tag: &str) -> Option<u64> {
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

fn lyrics_from_lrclib(track: LrclibTrack) -> Result<Lyrics, LyricsError> {
    let base = Lyrics { lines: Vec::new(), synced: false, source: LyricsSource::Lrclib, instrumental: false };
    if track.instrumental {
        return Ok(Lyrics { instrumental: true, ..base });
    }
    if let Some(synced) = track.synced_lyrics.as_deref().filter(|t| !t.trim().is_empty()) {
        let lines = parse_lrc(synced);
        if !lines.is_empty() {
            return Ok(Lyrics { lines, synced: true, ..base });
        }
    }
    if let Some(plain) = track.plain_lyrics.as_deref().filter(|t| !t.trim().is_empty()) {
        let lines = plain
            .trim()
            .lines()
            .map(|l| LyricLine::new(Duration::ZERO, l.trim_end().to_string()))
            .collect();
        return Ok(Lyrics { lines, ..base });
    }
    Err(LyricsError::NotFound)
}

async fn lrclib_get(client: &reqwest::Client, path: &str, query: &[(&str, String)]) -> Result<Option<reqwest::Response>, LyricsError> {
    let response = client
        .get(format!("{LRCLIB_URL}/{path}"))
        .query(query)
        .send()
        .await
        .map_err(|e| LyricsError::Temporary(t!("backend.lrclib_error", error = e).to_string()))?;
    match response.status() {
        reqwest::StatusCode::NOT_FOUND => Ok(None),
        status if status.is_success() => Ok(Some(response)),
        status => Err(LyricsError::Temporary(t!("backend.lrclib_status", status = status).to_string())),
    }
}

/// Busca en LRCLIB: primero la pista exacta y, si no está, el resultado de
/// búsqueda con la duración más parecida.
async fn fetch_lrclib(track: &TrackMeta) -> Result<Lyrics, LyricsError> {
    if track.title.is_empty() || track.artist.is_empty() {
        return Err(LyricsError::NotFound);
    }
    let client = reqwest::Client::builder()
        .user_agent(user_agent())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| LyricsError::Temporary(e.to_string()))?;
    let secs = track.duration.as_secs_f64();

    let query = [
        ("track_name", track.title.clone()),
        ("artist_name", track.artist.clone()),
        ("album_name", track.album.clone()),
        ("duration", format!("{}", secs.round() as u64)),
    ];
    if let Some(response) = lrclib_get(&client, "get", &query).await? {
        let found: LrclibTrack = response.json().await.map_err(|e| LyricsError::Temporary(e.to_string()))?;
        if let Ok(lyrics) = lyrics_from_lrclib(found) {
            return Ok(lyrics);
        }
    }

    let query = [("track_name", track.title.clone()), ("artist_name", track.artist.clone())];
    let Some(response) = lrclib_get(&client, "search", &query).await? else {
        return Err(LyricsError::NotFound);
    };
    let results: Vec<LrclibTrack> = response.json().await.map_err(|e| LyricsError::Temporary(e.to_string()))?;
    let best = results
        .into_iter()
        .filter_map(|t| {
            let diff = (t.duration? - secs).abs();
            let has_text = t.instrumental
                || t.synced_lyrics.as_deref().is_some_and(|l| !l.trim().is_empty())
                || t.plain_lyrics.as_deref().is_some_and(|l| !l.trim().is_empty());
            (diff <= DURATION_TOLERANCE_SECS && has_text).then_some((diff, t))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0));
    match best {
        Some((_, t)) => lyrics_from_lrclib(t),
        None => Err(LyricsError::NotFound),
    }
}

// --- caché ---------------------------------------------------------------

/// Older entries have only `ms` and `text`; the rest defaults.
#[derive(Serialize, Deserialize)]
struct CachedLine {
    ms: u64,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_ms: Option<u64>,
    /// only word times that came from the source; estimates are recomputed on load
    #[serde(default, skip_serializing_if = "Option::is_none")]
    words: Option<Vec<(u64, String)>>,
}

#[derive(Serialize, Deserialize)]
struct CachedLyrics {
    lines: Vec<CachedLine>,
    synced: bool,
    source: LyricsSource,
    #[serde(default)]
    instrumental: bool,
}

fn cache_path(track_id: &str) -> PathBuf {
    let dir = PathBuf::from(format!("{}/.cache/psst-tui/lyrics", env::var("HOME").unwrap_or_default()));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{track_id}.json"))
}

fn load_cached(track_id: &str) -> Option<Lyrics> {
    lyrics_from_json(&std::fs::read_to_string(cache_path(track_id)).ok()?)
}

fn lyrics_from_json(raw: &str) -> Option<Lyrics> {
    let cached: CachedLyrics = serde_json::from_str(raw).ok()?;
    Some(Lyrics {
        lines: cached
            .lines
            .into_iter()
            .map(|l| {
                let mut line = LyricLine::new(Duration::from_millis(l.ms), l.text);
                line.end = l.end_ms.map(Duration::from_millis);
                let segments: Option<Vec<words::Segment>> =
                    l.words.map(|w| w.into_iter().map(|(ms, t)| (Duration::from_millis(ms), t)).collect());
                // a malformed entry falls back to an estimate instead of misaligned highlighting
                if let Some(segments) = segments.filter(|s| s.iter().map(|(_, t)| t.as_str()).collect::<String>() == line.text) {
                    line.words = Some(segments);
                    line.words_timed = true;
                }
                line
            })
            .collect(),
        synced: cached.synced,
        source: cached.source,
        instrumental: cached.instrumental,
    })
}

fn store_cached(track_id: &str, lyrics: &Lyrics) {
    let Some(json) = lyrics_to_json(lyrics) else { return };
    let path = cache_path(track_id);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn lyrics_to_json(lyrics: &Lyrics) -> Option<String> {
    let cached = CachedLyrics {
        lines: lyrics
            .lines
            .iter()
            .map(|l| CachedLine {
                ms: l.start.as_millis() as u64,
                text: l.text.clone(),
                end_ms: l.end.map(|e| e.as_millis() as u64),
                words: l
                    .words
                    .as_ref()
                    .filter(|_| l.words_timed)
                    .map(|w| w.iter().map(|(t, s)| (t.as_millis() as u64, s.clone())).collect()),
            })
            .collect(),
        synced: lyrics.synced,
        source: lyrics.source,
        instrumental: lyrics.instrumental,
    };
    serde_json::to_string(&cached).ok()
}

/// Pistas sin letra en esta sesión: solo en memoria, se vuelven a probar al reiniciar.
fn not_found() -> &'static Mutex<HashSet<String>> {
    static NOT_FOUND: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    NOT_FOUND.get_or_init(Default::default)
}

/// Letra de la pista: caché en disco; si no, Spotify con reintentos ante
/// errores temporales (`on_retry` avisa antes de cada uno) y LRCLIB de respaldo.
pub async fn fetch_lyrics(session: &Session, track: &TrackMeta, on_retry: &dyn Fn()) -> Result<Lyrics, LyricsError> {
    let id62 = track
        .uri
        .strip_prefix("spotify:track:")
        .ok_or_else(|| LyricsError::Temporary(t!("backend.invalid_track_uri").to_string()))?;
    if let Some(mut cached) = load_cached(id62) {
        if cached.synced {
            fill_word_timing(&mut cached.lines);
        }
        return Ok(cached);
    }
    if not_found().lock().unwrap().contains(id62) {
        return Err(LyricsError::NotFound);
    }
    let id = SpotifyId::from_base62(id62).map_err(|e| LyricsError::Temporary(e.to_string()))?;

    let result = match fetch_spotify_with_retries(session, &id, on_retry).await {
        Ok(lyrics) => Ok(lyrics),
        Err(spotify_err) => match fetch_lrclib(track).await {
            Ok(lyrics) => Ok(lyrics),
            // "sin letra" solo si las dos fuentes lo dicen
            Err(LyricsError::NotFound) => Err(spotify_err),
            Err(lrclib_err) => match spotify_err {
                LyricsError::NotFound => Err(lrclib_err),
                temporary => Err(temporary),
            },
        },
    };
    // stored before `fill_word_timing`: only source timing goes to disk
    match &result {
        Ok(lyrics) => store_cached(id62, lyrics),
        Err(LyricsError::NotFound) => {
            not_found().lock().unwrap().insert(id62.to_string());
        }
        Err(LyricsError::Temporary(_)) => {}
    }
    result.map(|mut lyrics| {
        if lyrics.synced {
            fill_word_timing(&mut lyrics.lines);
        }
        lyrics
    })
}

/// Visible lines around a possibly fractional position, for the lyrics views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineWindow {
    /// first visible index
    pub lo: usize,
    /// last visible index (inclusive)
    pub hi: usize,
    /// index of `floor(pos)` relative to `lo`
    pub base: usize,
}

/// `context` lines on each side of `pos`, clamped to `0..len`. `None` when there are no
/// lines; a negative, out-of-range or non-finite `pos` is clamped onto the list.
pub fn line_window(len: usize, pos: f32, context: usize) -> Option<LineWindow> {
    let last = len.checked_sub(1)?;
    let pos = if pos.is_finite() { pos.clamp(0.0, last as f32) } else { 0.0 };
    let floor = (pos.floor() as usize).min(last);
    let ceil = (pos.ceil() as usize).min(last);
    let lo = floor.saturating_sub(context);
    let hi = (ceil + context).min(last);
    Some(LineWindow { lo, hi, base: floor - lo })
}

/// Previous, current and next line for the Fast synced view; empty when there are no lines.
pub fn synced_range(len: usize, current: Option<usize>) -> std::ops::Range<usize> {
    let center = current.unwrap_or(0).min(len.saturating_sub(1));
    let end = (center + 2).min(len);
    center.saturating_sub(1).min(end)..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotify_sin_sincronizar() {
        let json = r#"{"lyrics":{"syncType":"UNSYNCED","lines":[
            {"startTimeMs":"0","words":"uno"},{"startTimeMs":"0","words":"dos"}]}}"#;
        let l = parse_spotify(json.as_bytes()).unwrap();
        assert!(!l.synced);
        assert_eq!(l.lines.len(), 2);
    }

    #[test]
    fn spotify_sincronizada() {
        let json = r#"{"lyrics":{"syncType":"LINE_SYNCED","lines":[
            {"startTimeMs":"1200","words":"uno"},{"startTimeMs":"3400","words":"dos"}]}}"#;
        let l = parse_spotify(json.as_bytes()).unwrap();
        assert!(l.synced);
        assert_eq!(l.lines[1].start, Duration::from_millis(3400));
    }

    #[test]
    fn lrc_basico_y_fracciones() {
        let lines = parse_lrc("[00:01.5]uno\n[00:02.25]dos\n[01:03.123]tres\n[00:04]cuatro");
        let ms: Vec<u128> = lines.iter().map(|l| l.start.as_millis()).collect();
        assert_eq!(ms, vec![1500, 2250, 4000, 63123]);
        assert_eq!(lines[0].text, "uno");
    }

    #[test]
    fn lrc_varias_marcas_por_linea() {
        let lines = parse_lrc("[00:10.00][00:30.00]estribillo\n[00:20.00]estrofa");
        let got: Vec<(u128, &str)> = lines.iter().map(|l| (l.start.as_millis(), l.text.as_str())).collect();
        assert_eq!(got, vec![(10_000, "estribillo"), (20_000, "estrofa"), (30_000, "estribillo")]);
    }

    #[test]
    fn lrc_ignora_metadatos_y_aplica_offset() {
        let text = "[ar:Alguien]\n[ti:Algo]\n[offset:500]\n[00:02.00]hola\n\nsin marca\n[00:03.00]";
        let lines = parse_lrc(text);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start, Duration::from_millis(1500));
        assert_eq!(lines[1].text, "");
    }

    #[test]
    fn lrc_marcas_invalidas() {
        assert_eq!(parse_lrc_time("00:75.00"), None);
        assert_eq!(parse_lrc_time("ab:10"), None);
        assert_eq!(parse_lrc_time("02:05:50"), Some(125_500));
    }

    #[test]
    fn lrclib_prefiere_sincronizada_y_respeta_instrumental() {
        let t = LrclibTrack {
            duration: Some(200.0),
            instrumental: false,
            plain_lyrics: Some("a\nb".into()),
            synced_lyrics: Some("[00:01.00]a\n[00:02.00]b".into()),
        };
        assert!(lyrics_from_lrclib(t).unwrap().synced);
        let t = LrclibTrack { duration: None, instrumental: false, plain_lyrics: Some("a\nb".into()), synced_lyrics: None };
        let l = lyrics_from_lrclib(t).unwrap();
        assert!(!l.synced && l.lines.len() == 2);
        let t = LrclibTrack { duration: None, instrumental: true, plain_lyrics: None, synced_lyrics: None };
        assert!(lyrics_from_lrclib(t).unwrap().instrumental);
    }

    #[test]
    fn spotify_vacia_es_sin_letra() {
        let json = r#"{"lyrics":{"syncType":"LINE_SYNCED","lines":[]}}"#;
        assert!(matches!(parse_spotify(json.as_bytes()), Err(LyricsError::NotFound)));
    }

    #[test]
    fn line_window_empty_list() {
        assert_eq!(line_window(0, 0.0, 4), None);
        assert_eq!(line_window(0, 3.7, 4), None);
        assert_eq!(synced_range(0, None), 0..0);
        assert_eq!(synced_range(0, Some(5)), 0..0);
    }

    #[test]
    fn line_window_single_line() {
        let w = LineWindow { lo: 0, hi: 0, base: 0 };
        assert_eq!(line_window(1, 0.0, 4), Some(w));
        assert_eq!(line_window(1, 2.5, 4), Some(w));
        assert_eq!(synced_range(1, Some(0)), 0..1);
    }

    #[test]
    fn line_window_middle_and_edges() {
        assert_eq!(line_window(20, 10.0, 4), Some(LineWindow { lo: 6, hi: 14, base: 4 }));
        assert_eq!(line_window(20, 10.4, 4), Some(LineWindow { lo: 6, hi: 15, base: 4 }));
        assert_eq!(line_window(20, 1.0, 4), Some(LineWindow { lo: 0, hi: 5, base: 1 }));
        assert_eq!(line_window(20, 19.0, 4), Some(LineWindow { lo: 15, hi: 19, base: 4 }));
        assert_eq!(synced_range(20, Some(0)), 0..2);
        assert_eq!(synced_range(20, Some(10)), 9..12);
        assert_eq!(synced_range(20, Some(19)), 18..20);
        assert_eq!(synced_range(20, None), 0..2);
    }

    #[test]
    fn line_window_out_of_range_positions() {
        // an animated position can trail behind after the lines are replaced
        assert_eq!(line_window(3, 12.0, 4), Some(LineWindow { lo: 0, hi: 2, base: 2 }));
        assert_eq!(line_window(3, -2.0, 4), Some(LineWindow { lo: 0, hi: 2, base: 0 }));
        assert_eq!(line_window(3, f32::NAN, 4), Some(LineWindow { lo: 0, hi: 2, base: 0 }));
        assert_eq!(line_window(3, f32::INFINITY, 4), Some(LineWindow { lo: 0, hi: 2, base: 0 }));
        assert_eq!(synced_range(3, Some(7)), 1..3);
    }

    #[test]
    fn lrc_word_marks_with_offset_and_repeats() {
        let text = "[offset:200]\n[00:10.00][00:40.00]<00:10.00>Lanterns <00:10.80>over <00:11.50>water<00:12.40>\n[00:20.00]No marks here";
        let lines = parse_lrc(text);
        assert_eq!(lines.len(), 3);
        let first = &lines[0];
        assert_eq!(first.text, "Lanterns over water");
        assert!(first.words_timed);
        let w = first.words.as_ref().unwrap();
        assert_eq!(w.iter().map(|(t, s)| (t.as_millis(), s.as_str())).collect::<Vec<_>>(), vec![
            (9_800, "Lanterns "),
            (10_600, "over "),
            (11_300, "water")
        ]);
        assert_eq!(first.end, Some(Duration::from_millis(12_200)));
        assert!(lines[1].words.is_none() && lines[1].text == "No marks here");
        // the repeat at 00:40 carries its own shifted marks
        let again = &lines[2];
        assert_eq!(again.start, Duration::from_millis(39_800));
        assert_eq!(again.words.as_ref().unwrap()[1].0, Duration::from_millis(40_600));
        assert_eq!(again.end, Some(Duration::from_millis(42_200)));
    }

    #[test]
    fn spotify_end_time_and_syllables() {
        let json = r#"{"lyrics":{"syncType":"SYLLABLE_SYNCED","lines":[
            {"startTimeMs":"1000","endTimeMs":"2600","words":"Paper boats","syllables":[
                {"startTimeMs":"1000","numChars":"5"},{"startTimeMs":"1700","numChars":"5"}]},
            {"startTimeMs":"3000","endTimeMs":"0","words":"drift","syllables":[]}]}}"#;
        let l = parse_spotify(json.as_bytes()).unwrap();
        assert_eq!(l.lines[0].end, Some(Duration::from_millis(2_600)));
        assert!(l.lines[0].words_timed);
        assert_eq!(l.lines[0].words.as_ref().unwrap()[1], (Duration::from_millis(1_700), "boats".to_string()));
        // endTimeMs 0 means unknown; no syllables means no word timing yet
        assert_eq!(l.lines[1].end, None);
        assert!(l.lines[1].words.is_none());
    }

    #[test]
    fn fill_word_timing_estimates_and_keeps_real_marks() {
        let mut lines = vec![
            LyricLine::new(Duration::from_millis(0), "Morning trains leave early".into()),
            LyricLine::new(Duration::from_millis(4_000), "".into()),
            LyricLine::new(Duration::from_millis(5_000), "oh".into()),
            LyricLine::new(Duration::from_millis(30_000), "Gardens".into()),
        ];
        lines[3].words = Some(vec![(Duration::from_millis(30_000), "Gardens".into())]);
        lines[3].words_timed = true;
        fill_word_timing(&mut lines);
        assert!(!lines[0].words_timed);
        assert_eq!(lines[0].words.as_ref().unwrap().len(), 4);
        assert!(lines[0].end.unwrap() <= Duration::from_millis(4_000));
        assert!(lines[1].words.is_none());
        // a short line before a long break doesn't stretch to the next line
        assert_eq!(lines[2].end, Some(Duration::from_millis(5_800)));
        assert!(lines[3].words_timed);
        assert!(lines[3].end.unwrap() > Duration::from_millis(30_000));
        let p = lines[0].progress(Duration::from_millis(0)).unwrap();
        assert!(p.started_chars > 0 && !p.finished());
    }

    #[test]
    fn cache_keeps_source_marks_and_reads_old_entries() {
        // entry written before word timing existed
        let old = r#"{"lines":[{"ms":1000,"text":"Old entry"}],"synced":true,"source":"Spotify"}"#;
        let l = lyrics_from_json(old).unwrap();
        assert_eq!(l.lines[0].text, "Old entry");
        assert!(l.lines[0].words.is_none() && l.lines[0].end.is_none());

        let mut line = LyricLine::new(Duration::from_millis(1_000), "Kites rise".into());
        line.words = Some(vec![(Duration::from_millis(1_000), "Kites ".into()), (Duration::from_millis(1_500), "rise".into())]);
        line.words_timed = true;
        line.end = Some(Duration::from_millis(2_000));
        let mut estimated = LyricLine::new(Duration::from_millis(3_000), "Clouds pass".into());
        fill_word_timing(std::slice::from_mut(&mut estimated));
        let lyrics = Lyrics { lines: vec![line.clone(), estimated], synced: true, source: LyricsSource::Lrclib, instrumental: false };
        let back = lyrics_from_json(&lyrics_to_json(&lyrics).unwrap()).unwrap();
        assert_eq!(back.lines[0], line);
        // estimates are not stored
        assert!(back.lines[1].words.is_none());

        // marks that don't match the text are dropped
        let broken = r#"{"lines":[{"ms":0,"text":"Two words","words":[[0,"Other"]]}],"synced":true,"source":"Lrclib"}"#;
        assert!(lyrics_from_json(broken).unwrap().lines[0].words.is_none());
    }
}
