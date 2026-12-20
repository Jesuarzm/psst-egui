//! Lyrics from several sources behind [`LyricsProvider`], tried in order, with a disk cache.

mod betterlyrics;
mod cache;
mod health;
mod http;
mod kugou;
mod lrc;
mod lrclib;
mod lyricsplus;
mod matching;
mod race;
mod sources;
mod spotify;
mod timed;
mod ttml;
mod unison;
mod ytmusic;

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures::{future::BoxFuture, FutureExt};
use librespot_core::session::Session;
use serde::{Deserialize, Serialize};

use crate::{net::Monitor, words};

pub use http::set_app_version;
pub use sources::{
    choices_from_settings, choices_to_settings, forget_answers, in_default_order, parse_lyricsplus_url, SourceChoice, Sources, DEFAULT_LYRICSPLUS_URL,
};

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

/// Where lyrics come from. The variant names are stored in the disk cache: don't rename them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum LyricsSource {
    Spotify,
    LyricsPlus,
    BetterLyrics,
    Lrclib,
    Kugou,
    YoutubeMusic,
    Unison,
}

impl LyricsSource {
    /// Every source, in the default order.
    pub const ALL: [LyricsSource; 7] = [
        LyricsSource::Spotify,
        LyricsSource::LyricsPlus,
        LyricsSource::BetterLyrics,
        LyricsSource::Lrclib,
        LyricsSource::Kugou,
        LyricsSource::YoutubeMusic,
        LyricsSource::Unison,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LyricsSource::Spotify => "Spotify",
            LyricsSource::LyricsPlus => "LyricsPlus",
            LyricsSource::BetterLyrics => "Better Lyrics",
            LyricsSource::Lrclib => "LRCLIB",
            LyricsSource::Kugou => "KuGou",
            LyricsSource::YoutubeMusic => "YouTube Music",
            LyricsSource::Unison => "Unison",
        }
    }

    /// The project behind the source, for the link in the lyrics view.
    pub fn url(self) -> Option<&'static str> {
        match self {
            LyricsSource::LyricsPlus => Some("https://github.com/ibratabian17/LyricsPlus"),
            LyricsSource::BetterLyrics => Some("https://betterlyrics.org"),
            LyricsSource::Lrclib => Some("https://lrclib.net"),
            LyricsSource::Unison => Some("https://unison.betterlyrics.org"),
            LyricsSource::Spotify | LyricsSource::Kugou | LyricsSource::YoutubeMusic => None,
        }
    }
}

/// How finely lyrics are timed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum SyncLevel {
    Unsynced,
    Line,
    Word,
}

/// A translation that came with the lyrics, aligned with `Lyrics::lines` (empty = none).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceTranslation {
    /// language tag as the source gives it, e.g. `es` or `zh-Hans`
    pub lang: String,
    pub lines: Vec<String>,
}

/// Who to credit for these lyrics, for sources that ask for it (Unison).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Credit {
    /// page of these lyrics
    pub url: Option<String>,
    pub contributor: Option<String>,
    pub contributor_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    /// `false`: todas las líneas sin marca de tiempo, se muestran completas.
    pub synced: bool,
    pub source: LyricsSource,
    /// pista instrumental según la fuente: sin líneas.
    pub instrumental: bool,
    pub translations: Vec<SourceTranslation>,
    /// romanization from the source, aligned with `lines` (empty = none)
    pub romanization: Option<Vec<String>>,
    pub credit: Option<Credit>,
    /// length of the recording the lyrics were timed against, when the source says it; not cached
    pub recording: Option<Duration>,
}

impl Lyrics {
    fn empty(source: LyricsSource) -> Self {
        Self {
            lines: Vec::new(),
            synced: false,
            source,
            instrumental: false,
            translations: Vec::new(),
            romanization: None,
            credit: None,
            recording: None,
        }
    }

    fn from_ttml(source: LyricsSource, ttml: ttml::Ttml) -> Self {
        Self { lines: ttml.lines, synced: ttml.synced, translations: ttml.translations, romanization: ttml.romanization, ..Self::empty(source) }
    }

    /// `NotFound` when there is no text at all.
    fn or_not_found(self) -> Result<Self, LyricsError> {
        let has_text = self.instrumental || self.lines.iter().any(|l| !l.text.trim().is_empty());
        if has_text { Ok(self) } else { Err(LyricsError::NotFound) }
    }

    /// `Word` when at least half of the lines with text carry word times from the source.
    pub fn sync_level(&self) -> SyncLevel {
        if !self.synced {
            return SyncLevel::Unsynced;
        }
        let with_text = self.lines.iter().filter(|l| !l.text.trim().is_empty());
        let (total, timed) = with_text.fold((0, 0), |(n, t), l| (n + 1, t + l.words_timed as usize));
        if timed > 0 && timed * 2 >= total {
            SyncLevel::Word
        } else {
            SyncLevel::Line
        }
    }
}

/// A lyrics source. Any error moves on to the next one; only `NotFound` is remembered.
pub trait LyricsProvider: Send + Sync {
    fn source(&self) -> LyricsSource;

    /// Whether `TrackMeta::isrc` helps it, and so is worth waiting for.
    fn uses_isrc(&self) -> bool {
        false
    }

    /// Lyrics for `track`: synced if the source has them, with any translation and
    /// romanization it carries.
    fn fetch<'a>(&'a self, track: &'a TrackMeta) -> BoxFuture<'a, Result<Lyrics, LyricsError>>;
}

/// Why one source gave no lyrics.
#[derive(Debug)]
pub enum LyricsError {
    NotFound,
    Timeout,
    Failed(String),
}

/// How a source took part in a search that found nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// it answered: no lyrics for this recording
    NotFound,
    NoAnswer,
    Failed(String),
    /// not asked: see [`health`]
    Paused,
}

/// No lyrics, and what each source said, in priority order.
#[derive(Clone, Debug, Default)]
pub struct Miss {
    /// there is no connection; the sources were not asked, or couldn't be reached
    pub offline: bool,
    pub sources: Vec<(LyricsSource, Outcome)>,
}

impl Miss {
    /// Some source couldn't say, so asking again may help.
    pub fn retryable(&self) -> bool {
        self.sources.iter().any(|(_, o)| *o != Outcome::NotFound)
    }

    /// No source could say: not "no lyrics" but "couldn't look".
    pub fn failed(&self) -> bool {
        !self.sources.is_empty() && self.sources.iter().all(|(_, o)| *o != Outcome::NotFound)
    }
}

/// Lo que hace falta de la pista que suena para buscar su letra.
#[derive(Clone)]
pub struct TrackMeta {
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: Duration,
    /// looked up by [`fetch_lyrics`] for the sources that use it
    pub isrc: Option<String>,
}

/// `(track, source)` pairs known to have no lyrics: only in memory, asked again after a restart.
fn not_found() -> &'static Mutex<HashSet<(String, LyricsSource)>> {
    static NOT_FOUND: OnceLock<Mutex<HashSet<(String, LyricsSource)>>> = OnceLock::new();
    NOT_FOUND.get_or_init(Default::default)
}

/// Longest the sources that use the ISRC wait for it.
const ISRC_TIMEOUT: Duration = Duration::from_secs(1);

/// How to look for lyrics.
#[derive(Clone, Debug)]
pub struct Search {
    /// give another chance to the sources paused for failing
    pub retry: bool,
    /// prefer lyrics timed by word
    pub prefer_words: bool,
    pub sources: Sources,
}

/// Looks again for word times after this long: sources add them over time.
const IMPROVE_AGAIN: Duration = Duration::from_secs(30 * 24 * 3600);
/// The same when some source couldn't answer.
const IMPROVE_SOON: Duration = Duration::from_secs(24 * 3600);
/// The user chose these lyrics.
const NEVER: u64 = u64::MAX;

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Lyrics for a track: from the disk cache or else from the sources, asked in parallel (see
/// [`race`]). With `prefer_words`, lyrics without word times are given to `early` as soon as
/// they are found, and the search goes on for a moment; `Ok(None)` means nothing better came.
///
/// Cached lyrics from a source that is now turned off are only used if the others have none,
/// unless the user chose them.
pub async fn fetch_lyrics(session: &Session, net: &Monitor, track: &TrackMeta, search: &Search, early: &dyn Fn(Lyrics)) -> Result<Option<Lyrics>, Miss> {
    let Some(id62) = track.uri.strip_prefix("spotify:track:") else {
        return Err(Miss::default());
    };
    let cached = cache::load_cached(id62);
    // what the cached lyrics came from has nothing better to offer
    let order: Vec<_> = search.sources.order.iter().copied().filter(|s| cached.as_ref().is_none_or(|(l, _)| l.source != *s)).collect();
    if order.is_empty() {
        return cached.map(|(lyrics, _)| Some(for_display(lyrics))).ok_or_else(Miss::default);
    }
    let replace = cached.as_ref().is_some_and(|(l, after)| *after != Some(NEVER) && !search.sources.order.contains(&l.source));
    if let Some((lyrics, improve_after)) = cached.as_ref().filter(|_| !replace) {
        let improvable = search.prefer_words && !lyrics.instrumental && lyrics.sync_level() < SyncLevel::Word;
        if !improvable || improve_after.is_some_and(|at| unix_now() < at) {
            return Ok(Some(for_display(lyrics.clone())));
        }
        early(for_display(lyrics.clone()));
    }
    if !net.online().await {
        return match cached {
            Some((lyrics, _)) => Ok(replace.then(|| for_display(lyrics))),
            None => Err(Miss { offline: true, sources: Vec::new() }),
        };
    }

    let have = cached.as_ref().filter(|_| !replace).map(|(lyrics, _)| lyrics.sync_level());
    let show_early = |lyrics: &Lyrics| early(for_display(lyrics.clone()));
    let improve = search.prefer_words.then_some(race::Improve { have, early: &show_early });
    let (race, skipped) = ask(session, track, id62, order, &search.sources, search.retry, improve).await;

    let all_answered = race.unfinished.is_empty() && race.misses.iter().chain(&skipped).all(|(_, o)| *o == Outcome::NotFound);
    let improve_after = search.prefer_words.then(|| unix_now() + if all_answered { IMPROVE_AGAIN } else { IMPROVE_SOON }.as_secs());
    if let Some(lyrics) = race.winner {
        // stored before the estimates: only source timing goes to disk
        cache::store_cached(id62, &lyrics, improve_after);
        return Ok((!race.shown).then(|| for_display(lyrics)));
    }
    if let Some((lyrics, _)) = cached {
        cache::store_cached(id62, &lyrics, improve_after);
        return Ok(replace.then(|| for_display(lyrics)));
    }
    Err(miss(net, race, skipped, &search.sources.order).await)
}

/// Lyrics from the source after `current`, or from the next one that has the song, going
/// round. They replace the saved ones for good.
pub async fn fetch_other(session: &Session, net: &Monitor, track: &TrackMeta, current: LyricsSource, sources: &Sources) -> Result<Lyrics, Miss> {
    let Some(id62) = track.uri.strip_prefix("spotify:track:") else {
        return Err(Miss::default());
    };
    if !net.online().await {
        return Err(Miss { offline: true, sources: Vec::new() });
    }
    let (race, skipped) = ask(session, track, id62, sources_after(current, &sources.order), sources, true, None).await;
    if let Some(lyrics) = race.winner {
        cache::store_cached(id62, &lyrics, Some(NEVER));
        return Ok(for_display(lyrics));
    }
    Err(miss(net, race, skipped, &sources.order).await)
}

/// The other sources of `order`, starting with the one after `current`, or with the first if
/// `current` is turned off.
fn sources_after(current: LyricsSource, order: &[LyricsSource]) -> Vec<LyricsSource> {
    let next = order.iter().position(|s| *s == current).map_or(0, |at| at + 1);
    let (before, after) = order.split_at(next);
    after.iter().chain(before).copied().filter(|s| *s != current).collect()
}

async fn miss(net: &Monitor, race: race::Race, skipped: Vec<(LyricsSource, Outcome)>, order: &[LyricsSource]) -> Miss {
    let mut sources = skipped;
    sources.extend(race.misses);
    sources.extend(race.unfinished.into_iter().map(|s| (s, Outcome::NoAnswer)));
    sources.sort_by_key(|(source, _)| order.iter().position(|s| s == source));
    let miss = Miss { sources, offline: false };
    // nobody answered: their fault or ours?
    let offline = miss.failed() && !net.check().await;
    Miss { offline, ..miss }
}

/// Asks the sources of `order` that are worth asking. Also returns the ones left out.
async fn ask(
    session: &Session,
    track: &TrackMeta,
    id62: &str,
    order: Vec<LyricsSource>,
    sources: &Sources,
    retry: bool,
    improve: Option<race::Improve<'_>>,
) -> (race::Race, Vec<(LyricsSource, Outcome)>) {
    let begin = Instant::now();
    let mut skipped: Vec<(LyricsSource, Outcome)> = Vec::new();
    let mut providers = Vec::new();
    // the other sources go by name
    let named = !track.title.is_empty() && !track.artist.is_empty();
    for source in order.into_iter().filter(|s| named || *s == LyricsSource::Spotify) {
        if not_found().lock().unwrap().contains(&(id62.to_string(), source)) {
            skipped.push((source, Outcome::NotFound));
        } else if health::health().paused(source, retry, begin) {
            skipped.push((source, Outcome::Paused));
        } else {
            providers.push(provider(source, session, sources));
        }
    }

    // asked once, by the first source that needs it
    let isrc = async { tokio::time::timeout(ISRC_TIMEOUT, spotify::isrc(session, id62)).await.ok().flatten() }.boxed().shared();
    let jobs = providers
        .iter()
        .map(|provider| {
            let isrc = isrc.clone();
            let fetch = async move {
                let lyrics = if provider.uses_isrc() {
                    provider.fetch(&TrackMeta { isrc: isrc.await, ..track.clone() }).await?
                } else {
                    provider.fetch(track).await?
                };
                // by name and length, the sung version passes for the instrumental one
                if provider.source() != LyricsSource::Spotify && !lyrics.instrumental && matching::without_vocals(&track.title) {
                    return Err(LyricsError::NotFound);
                }
                Ok(lyrics)
            };
            race::Job { source: provider.source(), fetch: fetch.boxed() }
        })
        .collect();
    let race = race::run(jobs, track.duration, improve).await;

    let mut answered: Vec<LyricsSource> = race.winner.iter().map(|l| l.source).collect();
    let mut failed = Vec::new();
    for (source, outcome) in &race.misses {
        if *outcome == Outcome::NotFound {
            answered.push(*source);
            not_found().lock().unwrap().insert((id62.to_string(), *source));
        } else {
            failed.push(*source);
            log::warn!("lyrics: {}: {outcome:?}", source.label());
        }
    }
    health::health().record(&answered, &failed, Instant::now());

    let took = begin.elapsed().as_secs_f32();
    match &race.winner {
        Some(l) => log::info!("lyrics: {} lines from {} ({:?}) in {took:.1} s", l.lines.len(), l.source.label(), l.sync_level()),
        None => log::info!("lyrics: none found in {took:.1} s"),
    }
    (race, skipped)
}

fn provider<'s>(source: LyricsSource, session: &'s Session, sources: &Sources) -> Box<dyn LyricsProvider + 's> {
    web_provider(source, sources).unwrap_or_else(|| Box::new(spotify::Spotify { session }))
}

/// The sources that need no Spotify session.
fn web_provider(source: LyricsSource, sources: &Sources) -> Option<Box<dyn LyricsProvider>> {
    Some(match source {
        LyricsSource::Spotify => return None,
        LyricsSource::LyricsPlus => Box::new(lyricsplus::LyricsPlus {
            url: sources.lyricsplus_url.clone().unwrap_or_else(|| lyricsplus::DEFAULT_URL.to_string()),
        }),
        LyricsSource::BetterLyrics => Box::new(betterlyrics::BetterLyrics),
        LyricsSource::Lrclib => Box::new(lrclib::Lrclib),
        LyricsSource::Kugou => Box::new(kugou::Kugou),
        LyricsSource::YoutubeMusic => Box::new(ytmusic::YoutubeMusic),
        LyricsSource::Unison => Box::new(unison::Unison),
    })
}

/// Has something to translate or pronounce, unlike "♪", "…" or "1, 2, 3".
pub fn has_letters(text: &str) -> bool {
    text.chars().any(char::is_alphabetic)
}

/// A line that marks a break without vocals: empty, "♪", "♪♪", "-"…
pub fn is_pause(text: &str) -> bool {
    !text.chars().any(char::is_alphanumeric)
}

/// Positions left after keeping only the first of each run of pauses.
fn without_repeated_pauses<'a>(texts: impl Iterator<Item = &'a str>) -> Vec<usize> {
    let mut after_pause = false;
    let mut keep = Vec::new();
    for (i, text) in texts.enumerate() {
        let pause = is_pause(text);
        if !(pause && after_pause) {
            keep.push(i);
        }
        after_pause = pause;
    }
    keep
}

/// Runs of pauses as a single one.
pub(crate) fn collapse_pauses(lines: &[String]) -> Vec<String> {
    without_repeated_pauses(lines.iter().map(String::as_str)).into_iter().map(|i| lines[i].clone()).collect()
}

/// Translation or pronunciation worth showing under `original`: not for lines without
/// letters, nor when it says the same.
pub fn shown_extra<'a>(original: &str, extra: &'a str) -> Option<&'a str> {
    let bare = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let extra = extra.trim();
    (has_letters(original) && !is_pause(extra) && bare(original) != bare(extra)).then_some(extra)
}

/// Ready to be shown: one line, without text, for each break, and word times estimated where
/// the source has none.
fn for_display(mut lyrics: Lyrics) -> Lyrics {
    let keep = without_repeated_pauses(lyrics.lines.iter().map(|l| l.text.as_str()));
    let pick = |lines: &[String]| keep.iter().map(|&i| lines.get(i).cloned().unwrap_or_default()).collect::<Vec<_>>();
    for t in &mut lyrics.translations {
        t.lines = pick(&t.lines);
    }
    lyrics.romanization = lyrics.romanization.as_deref().map(pick);
    lyrics.lines = keep.iter().map(|&i| lyrics.lines[i].clone()).collect();
    for line in lyrics.lines.iter_mut().filter(|l| is_pause(&l.text)) {
        line.text.clear();
        line.words = None;
        line.words_timed = false;
    }
    if lyrics.synced {
        fill_word_timing(&mut lyrics.lines);
    }
    lyrics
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

/// The current line and `context` more on each side, for the Fast synced view; empty when
/// there are no lines.
pub fn synced_range(len: usize, current: Option<usize>, context: usize) -> std::ops::Range<usize> {
    let center = current.unwrap_or(0).min(len.saturating_sub(1));
    let end = (center + context + 1).min(len);
    center.saturating_sub(context).min(end)..end
}

#[cfg(test)]
mod tests {
    use super::{cache::*, lrc::*, lrclib::*, spotify::parse_spotify, *};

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
            track_name: String::new(),
            duration: Some(200.0),
            instrumental: false,
            plain_lyrics: Some("a\nb".into()),
            synced_lyrics: Some("[00:01.00]a\n[00:02.00]b".into()),
        };
        assert!(lyrics_from_lrclib(t).unwrap().synced);
        let t = LrclibTrack { track_name: String::new(), duration: None, instrumental: false, plain_lyrics: Some("a\nb".into()), synced_lyrics: None };
        let l = lyrics_from_lrclib(t).unwrap();
        assert!(!l.synced && l.lines.len() == 2);
        let t = LrclibTrack { track_name: String::new(), duration: None, instrumental: true, plain_lyrics: None, synced_lyrics: None };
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
        assert_eq!(synced_range(0, None, 1), 0..0);
        assert_eq!(synced_range(0, Some(5), 1), 0..0);
    }

    #[test]
    fn line_window_single_line() {
        let w = LineWindow { lo: 0, hi: 0, base: 0 };
        assert_eq!(line_window(1, 0.0, 4), Some(w));
        assert_eq!(line_window(1, 2.5, 4), Some(w));
        assert_eq!(synced_range(1, Some(0), 1), 0..1);
    }

    #[test]
    fn line_window_middle_and_edges() {
        assert_eq!(line_window(20, 10.0, 4), Some(LineWindow { lo: 6, hi: 14, base: 4 }));
        assert_eq!(line_window(20, 10.4, 4), Some(LineWindow { lo: 6, hi: 15, base: 4 }));
        assert_eq!(line_window(20, 1.0, 4), Some(LineWindow { lo: 0, hi: 5, base: 1 }));
        assert_eq!(line_window(20, 19.0, 4), Some(LineWindow { lo: 15, hi: 19, base: 4 }));
        assert_eq!(synced_range(20, Some(0), 1), 0..2);
        assert_eq!(synced_range(20, Some(10), 1), 9..12);
        assert_eq!(synced_range(20, Some(19), 1), 18..20);
        assert_eq!(synced_range(20, None, 1), 0..2);
    }

    #[test]
    fn line_window_out_of_range_positions() {
        // an animated position can trail behind after the lines are replaced
        assert_eq!(line_window(3, 12.0, 4), Some(LineWindow { lo: 0, hi: 2, base: 2 }));
        assert_eq!(line_window(3, -2.0, 4), Some(LineWindow { lo: 0, hi: 2, base: 0 }));
        assert_eq!(line_window(3, f32::NAN, 4), Some(LineWindow { lo: 0, hi: 2, base: 0 }));
        assert_eq!(line_window(3, f32::INFINITY, 4), Some(LineWindow { lo: 0, hi: 2, base: 0 }));
        assert_eq!(synced_range(3, Some(7), 1), 1..3);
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
        let l = lyrics_from_json(old).unwrap().0;
        assert_eq!(l.lines[0].text, "Old entry");
        assert!(l.lines[0].words.is_none() && l.lines[0].end.is_none());

        let mut line = LyricLine::new(Duration::from_millis(1_000), "Kites rise".into());
        line.words = Some(vec![(Duration::from_millis(1_000), "Kites ".into()), (Duration::from_millis(1_500), "rise".into())]);
        line.words_timed = true;
        line.end = Some(Duration::from_millis(2_000));
        let mut estimated = LyricLine::new(Duration::from_millis(3_000), "Clouds pass".into());
        fill_word_timing(std::slice::from_mut(&mut estimated));
        let lyrics = Lyrics {
            lines: vec![line.clone(), estimated],
            synced: true,
            translations: vec![SourceTranslation { lang: "es".into(), lines: vec!["Suben cometas".into(), String::new()] }],
            romanization: Some(vec!["a".into(), String::new()]),
            credit: Some(Credit { contributor: Some("Invented Person".into()), ..Credit::default() }),
            ..Lyrics::empty(LyricsSource::Lrclib)
        };
        let (back, improve_after) = lyrics_from_json(&lyrics_to_json(&lyrics, Some(7)).unwrap()).unwrap();
        assert_eq!(improve_after, Some(7));
        assert_eq!(back.lines[0], line);
        assert_eq!((&back.translations, &back.romanization, &back.credit), (&lyrics.translations, &lyrics.romanization, &lyrics.credit));
        // estimates are not stored
        assert!(back.lines[1].words.is_none());

        // marks that don't match the text are dropped
        let broken = r#"{"lines":[{"ms":0,"text":"Two words","words":[[0,"Other"]]}],"synced":true,"source":"Lrclib"}"#;
        assert!(lyrics_from_json(broken).unwrap().0.lines[0].words.is_none());
    }

    #[test]
    fn sync_level_needs_word_times_on_most_lines() {
        let mut l = Lyrics { lines: parse_lrc("[00:01.00]<00:01.00>Paper <00:01.50>moon\n[00:03.00]Slow tide\n[00:05.00]Old map"), ..Lyrics::empty(LyricsSource::Lrclib) };
        assert_eq!(l.sync_level(), SyncLevel::Unsynced);
        l.synced = true;
        assert_eq!(l.sync_level(), SyncLevel::Line);
        l.lines.pop();
        assert_eq!(l.sync_level(), SyncLevel::Word);
        // estimates don't count
        l.lines.remove(0);
        fill_word_timing(&mut l.lines);
        assert_eq!(l.sync_level(), SyncLevel::Line);
    }

    /// Asks every web source for one real song and prints only counts. Needs network:
    /// `LYRICS_PROBE="title|artist|album|seconds|isrc" cargo test -p psst-backend live_sources -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_sources() {
        let probe = std::env::var("LYRICS_PROBE").expect("LYRICS_PROBE=title|artist|album|seconds|isrc");
        let f: Vec<&str> = probe.split('|').collect();
        let track = TrackMeta {
            uri: String::new(),
            title: f[0].into(),
            artist: f[1].into(),
            album: f[2].into(),
            duration: Duration::from_secs(f[3].parse().unwrap()),
            isrc: f.get(4).map(|s| s.to_string()),
        };
        for provider in LyricsSource::ALL.into_iter().filter_map(|s| web_provider(s, &Sources::default())) {
            let begin = std::time::Instant::now();
            let result = provider.fetch(&track).await;
            let name = provider.source().label();
            let took = begin.elapsed().as_secs_f32();
            match result {
                Ok(l) => println!(
                    "{name}: {:?}, {} lines, fits={}, recording={:?}, translations={:?}, romanized={}, credit={}, {took:.1}s",
                    l.sync_level(),
                    l.lines.len(),
                    matching::fits(&l, track.duration),
                    l.recording,
                    l.translations.iter().map(|t| (t.lang.as_str(), t.lines.iter().filter(|s| !s.is_empty()).count())).collect::<Vec<_>>(),
                    l.romanization.as_ref().map_or(0, |r| r.iter().filter(|s| !s.is_empty()).count()),
                    l.credit.is_some(),
                ),
                Err(e) => println!("{name}: {e:?}, {took:.1}s"),
            }
        }
    }

    #[test]
    fn a_miss_is_an_error_only_when_nobody_could_say() {
        let miss = |outcomes: &[Outcome]| Miss { offline: false, sources: LyricsSource::ALL.into_iter().zip(outcomes.iter().cloned()).collect() };
        let none = miss(&[Outcome::NotFound, Outcome::NotFound]);
        assert!(!none.failed() && !none.retryable());
        let mixed = miss(&[Outcome::NotFound, Outcome::NoAnswer]);
        assert!(!mixed.failed() && mixed.retryable());
        let broken = miss(&[Outcome::Failed("HTTP 500".into()), Outcome::NoAnswer, Outcome::Paused]);
        assert!(broken.failed() && broken.retryable());
        assert!(!Miss::default().failed() && !Miss::default().retryable());
    }

    /// The whole search for real tracks, with the saved Spotify session (use a copy of HOME):
    /// `LYRICS_TRACKS="uri|title|artist|seconds;…"`. Prints only counts.
    #[tokio::test]
    #[ignore]
    async fn live_search() {
        let session = crate::library::connect().await;
        let net = Monitor::new(|| {});
        let search = Search { retry: false, prefer_words: true, sources: Sources { order: LyricsSource::ALL.to_vec(), lyricsplus_url: None } };
        for entry in std::env::var("LYRICS_TRACKS").expect("LYRICS_TRACKS=uri|title|artist|seconds;…").split(';') {
            let f: Vec<&str> = entry.split('|').collect();
            let track = TrackMeta {
                uri: f[0].into(),
                title: f[1].into(),
                artist: f[2].into(),
                album: String::new(),
                duration: Duration::from_secs(f[3].parse().unwrap()),
                isrc: None,
            };
            for round in ["first", "again"] {
                let begin = Instant::now();
                let early = |l: Lyrics| println!("RESULT {} {round}: first {:?} from {}, {:.2} s", track.title, l.sync_level(), l.source.label(), begin.elapsed().as_secs_f32());
                let what = match fetch_lyrics(&session, &net, &track, &search, &early).await {
                    Ok(None) => "nothing better".into(),
                    Ok(Some(l)) if l.instrumental => format!("instrumental, from {}", l.source.label()),
                    Ok(Some(l)) => format!("{} lines from {}, {:?}", l.lines.len(), l.source.label(), l.sync_level()),
                    Err(m) => format!("failed={} retryable={} {:?}", m.failed(), m.retryable(), m.sources),
                };
                println!("RESULT {} {round}: {what}, {:.2} s", track.title, begin.elapsed().as_secs_f32());
            }
        }
    }

    #[test]
    fn breaks_are_one_line_without_extras() {
        let texts = ["Copper rain", "♪", "", " ♪♪ ", "Two roofs", "-", "1, 2, 3", ""];
        let mut lyrics = Lyrics { synced: true, ..Lyrics::empty(LyricsSource::Lrclib) };
        lyrics.lines = texts.iter().enumerate().map(|(i, t)| LyricLine::new(Duration::from_secs(i as u64 * 5), t.to_string())).collect();
        lyrics.romanization = Some((0..8).map(|i| i.to_string()).collect());
        lyrics.translations = vec![SourceTranslation { lang: "es".into(), lines: (0..8).map(|i| i.to_string()).collect() }];
        let l = for_display(lyrics);
        let shown: Vec<&str> = l.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(shown, ["Copper rain", "", "Two roofs", "", "1, 2, 3", ""]);
        // the break starts with its first line, and what comes with the lyrics follows
        assert_eq!(l.lines[1].start, Duration::from_secs(5));
        assert_eq!(l.romanization.unwrap(), ["0", "1", "4", "5", "6", "7"]);
        assert_eq!(l.translations[0].lines[2], "4");
        assert!(l.lines[1].words.is_none() && l.lines[2].words.is_some());

        assert_eq!(shown_extra("Copper rain", " Lluvia de cobre "), Some("Lluvia de cobre"));
        assert_eq!(shown_extra("♪", "♪"), None);
        assert_eq!(shown_extra("1, 2, 3", "uno, dos, tres"), None);
        assert_eq!(shown_extra("Copper rain", "copper rain!"), None);
        assert_eq!(shown_extra("紙の船", "kami no fune"), Some("kami no fune"));
    }

    #[test]
    fn other_sources_go_round() {
        use LyricsSource::*;
        let sources_after = |current| super::sources_after(current, &LyricsSource::ALL);
        assert_eq!(sources_after(Spotify), [LyricsPlus, BetterLyrics, Lrclib, Kugou, YoutubeMusic, Unison]);
        assert_eq!(sources_after(Kugou), [YoutubeMusic, Unison, Spotify, LyricsPlus, BetterLyrics, Lrclib]);
        assert_eq!(sources_after(Unison)[0], Spotify);
        // in the user's order, without the ones turned off
        let order = [Lrclib, Spotify, Unison];
        assert_eq!(super::sources_after(Spotify, &order), [Unison, Lrclib]);
        assert_eq!(super::sources_after(Kugou, &order), order);
        assert!(super::sources_after(Spotify, &[Spotify]).is_empty());
    }
}
