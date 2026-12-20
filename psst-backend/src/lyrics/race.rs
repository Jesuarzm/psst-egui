//! Asks several sources at once and picks the answer by priority, not by speed.

use std::{cell::Cell, time::Duration};

use futures::{future::BoxFuture, stream, StreamExt};

use super::{matching, Lyrics, LyricsError, LyricsSource, Outcome, SyncLevel};

/// Sources asked at the same time. The first ones usually settle it, so the last ones are
/// often never bothered.
const MAX_PARALLEL: usize = 4;
/// For each source, however many requests it needs.
const SOURCE_TIMEOUT: Duration = Duration::from_secs(4);
/// For the whole search; whoever hasn't answered by then is ignored.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Once some source has lyrics, how long the ones before it still have to answer.
const GRACE: Duration = Duration::from_millis(1_500);

/// From the start, how long to look for lyrics timed by word when the ones found are not.
const IMPROVE_TIMEOUT: Duration = Duration::from_secs(3);
/// A source silent for this long when the search ends counts as not answering.
const SILENT: Duration = Duration::from_millis(2_500);

/// The user prefers lyrics timed by word.
pub(super) struct Improve<'a> {
    /// what there is already, from the cache; only something better wins
    pub have: Option<SyncLevel>,
    /// called with the first lyrics found, to show them while the search goes on
    pub early: &'a dyn Fn(&Lyrics),
}

pub(super) struct Job<'a> {
    pub source: LyricsSource,
    pub fetch: BoxFuture<'a, Result<Lyrics, LyricsError>>,
}

pub(super) struct Race {
    pub winner: Option<Lyrics>,
    /// the winner was already given to [`Improve::early`]
    pub shown: bool,
    /// the sources that answered or failed without lyrics for this track, and the ones
    /// that were too slow
    pub misses: Vec<(LyricsSource, Outcome)>,
    /// cut off before they had time to answer
    pub unfinished: Vec<LyricsSource>,
}

type Answer = Result<Lyrics, Outcome>;

/// `jobs` in priority order. A source with lyrics wins as soon as every source before it has
/// none. With `improve`, the search then goes on a little if those lyrics aren't timed by word.
pub(super) async fn run(jobs: Vec<Job<'_>>, track_length: Duration, improve: Option<Improve<'_>>) -> Race {
    let begin = tokio::time::Instant::now();
    let sources: Vec<LyricsSource> = jobs.iter().map(|j| j.source).collect();
    let started: Vec<Cell<Option<tokio::time::Instant>>> = jobs.iter().map(|_| Cell::new(None)).collect();
    let mut settled: Vec<Option<Answer>> = jobs.iter().map(|_| None).collect();
    let mut answers = stream::iter(jobs.into_iter().enumerate())
        .map(|(i, job)| {
            let started = &started;
            async move {
                started[i].set(Some(tokio::time::Instant::now()));
                let answer = match tokio::time::timeout(SOURCE_TIMEOUT, job.fetch).await {
                    Ok(Ok(lyrics)) if matching::fits(&lyrics, track_length) => Ok(lyrics),
                    Ok(Ok(_)) | Ok(Err(LyricsError::NotFound)) => Err(Outcome::NotFound),
                    Ok(Err(LyricsError::Timeout)) | Err(_) => Err(Outcome::NoAnswer),
                    Ok(Err(LyricsError::Failed(e))) => Err(Outcome::Failed(e)),
                };
                (i, answer)
            }
        })
        .buffer_unordered(MAX_PARALLEL);

    let have = improve.as_ref().and_then(|i| i.have);
    let mut winner = None;
    if have.is_none() {
        let mut deadline = begin + TOTAL_TIMEOUT;
        while let Ok(Some((i, answer))) = tokio::time::timeout_at(deadline, answers.next()).await {
            if answer.is_ok() {
                deadline = deadline.min(tokio::time::Instant::now() + GRACE);
            }
            settled[i] = Some(answer);
            let first_open = settled.iter().find(|s| !matches!(s, Some(Err(_))));
            if matches!(first_open, Some(Some(Ok(_)))) {
                break;
            }
        }
        winner = settled.iter().position(|s| matches!(s, Some(Ok(_))));
    }
    let before_winner = winner.unwrap_or(0);

    let mut shown = false;
    if let Some(improve) = improve {
        let first = winner.and_then(|i| settled[i].as_ref()?.as_ref().ok());
        let instrumental = first.is_some_and(|l| l.instrumental);
        if let Some(level) = have.or(first.map(Lyrics::sync_level)).filter(|l| *l < SyncLevel::Word && !instrumental) {
            if let Some(first) = first {
                (improve.early)(first);
                shown = true;
            }
            while !settled.iter().any(|s| level_of(s) == Some(SyncLevel::Word)) {
                let Ok(Some((i, answer))) = tokio::time::timeout_at(begin + IMPROVE_TIMEOUT, answers.next()).await else { break };
                settled[i] = Some(answer);
            }
            let best = (0..settled.len()).rev().max_by_key(|&i| level_of(&settled[i]));
            if let Some(best) = best.filter(|&i| level_of(&settled[i]) > Some(level)) {
                winner = Some(best);
                shown = false;
            }
        }
    }
    drop(answers);

    let mut race = Race { winner: None, shown, misses: Vec::new(), unfinished: Vec::new() };
    for (i, (source, answer)) in sources.into_iter().zip(settled).enumerate() {
        let silent = started[i].get().is_some_and(|at| at.elapsed() >= SILENT);
        match answer {
            Some(Ok(lyrics)) if winner == Some(i) => race.winner = Some(lyrics),
            // it has lyrics too, not the ones chosen
            Some(Ok(_)) => {}
            Some(Err(outcome)) => race.misses.push((source, outcome)),
            // the winner was chosen without waiting for it any longer
            None if silent || i < before_winner => race.misses.push((source, Outcome::NoAnswer)),
            None => race.unfinished.push(source),
        }
    }
    race
}

/// How well a source's answer is timed, if it can replace lyrics already found: only when the
/// length of its recording is known to match.
fn level_of(answer: &Option<Answer>) -> Option<SyncLevel> {
    let lyrics = answer.as_ref()?.as_ref().ok()?;
    (!lyrics.instrumental && matching::checked_length(lyrics)).then(|| lyrics.sync_level())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use futures::FutureExt;
    use tokio::time::{sleep, Instant};

    use super::{super::LyricLine, *};
    use LyricsSource::*;

    const LENGTH: Duration = Duration::from_secs(180);

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    fn after<'a>(source: LyricsSource, delay: u64, result: Result<Lyrics, LyricsError>) -> Job<'a> {
        Job { source, fetch: async move { sleep(ms(delay)).await; result }.boxed() }
    }

    /// Never answers, like a server that accepts the connection and stays silent.
    fn hangs<'a>(source: LyricsSource) -> Job<'a> {
        Job { source, fetch: futures::future::pending().boxed() }
    }

    fn found(source: LyricsSource) -> Result<Lyrics, LyricsError> {
        Ok(Lyrics { synced: true, lines: vec![LyricLine::new(ms(1_000), "Copper rain".into())], ..Lyrics::empty(source) })
    }

    fn missing() -> Result<Lyrics, LyricsError> {
        Err(LyricsError::NotFound)
    }

    #[tokio::test(start_paused = true)]
    async fn silent_source_does_not_hide_the_others() {
        let begin = Instant::now();
        let race = run(vec![after(Spotify, 200, missing()), hangs(LyricsPlus), after(Lrclib, 300, found(Lrclib))], LENGTH, None).await;
        assert_eq!(race.winner.unwrap().source, Lrclib);
        assert_eq!(race.misses, vec![(Spotify, Outcome::NotFound), (LyricsPlus, Outcome::NoAnswer)]);
        // 300 ms of the answer plus the grace period, not the whole timeout
        assert!(begin.elapsed() <= ms(1_900));
    }

    #[tokio::test(start_paused = true)]
    async fn instrumental_with_a_silent_source() {
        // one source knows it is instrumental
        let instrumental = Lyrics { instrumental: true, ..Lyrics::empty(Lrclib) };
        let race = run(vec![after(Spotify, 200, missing()), hangs(LyricsPlus), after(Lrclib, 300, Ok(instrumental))], LENGTH, None).await;
        assert!(race.winner.unwrap().instrumental);
        // nobody has anything: every answer is kept, the silent one apart
        let race = run(vec![after(Spotify, 200, missing()), hangs(LyricsPlus), after(Kugou, 900, missing())], LENGTH, None).await;
        assert!(race.winner.is_none() && race.unfinished.is_empty());
        assert_eq!(race.misses, vec![(Spotify, Outcome::NotFound), (LyricsPlus, Outcome::NoAnswer), (Kugou, Outcome::NotFound)]);
    }

    #[tokio::test(start_paused = true)]
    async fn priority_beats_speed_without_waiting_for_the_rest() {
        let begin = Instant::now();
        let race = run(vec![after(Spotify, 700, found(Spotify)), after(LyricsPlus, 100, found(LyricsPlus)), hangs(Lrclib)], LENGTH, None).await;
        assert_eq!(race.winner.unwrap().source, Spotify);
        assert!(race.misses.is_empty() && race.unfinished == [Lrclib]);
        assert!(begin.elapsed() < ms(800), "waited for a lower priority");
    }

    #[tokio::test(start_paused = true)]
    async fn the_whole_search_is_bounded() {
        let begin = Instant::now();
        let race = run(LyricsSource::ALL.into_iter().map(hangs).collect(), LENGTH, None).await;
        assert!(begin.elapsed() <= ms(5_100));
        assert_eq!(race.misses.len(), MAX_PARALLEL);
        assert_eq!(race.unfinished.len(), LyricsSource::ALL.len() - MAX_PARALLEL);
        // at the deadline, a lower priority that did answer is used
        let mut jobs: Vec<Job> = [Spotify, LyricsPlus, BetterLyrics].into_iter().map(hangs).collect();
        jobs.extend([after(Lrclib, 100, missing()), after(Kugou, 100, found(Kugou)), after(YoutubeMusic, 3_900, missing())]);
        let race = run(jobs, LENGTH, None).await;
        assert_eq!(race.winner.unwrap().source, Kugou);
        // the silent ones before it count as failures; nothing after it does
        assert_eq!(race.misses.iter().filter(|(_, o)| *o == Outcome::NoAnswer).count(), 3);
        assert_eq!(race.misses.len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn few_requests_at_once_and_none_after_a_winner() {
        let (active, peak, started) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        let job = |source, result| {
            let (active, peak, started) = (&active, &peak, &started);
            let fetch = async move {
                started.fetch_add(1, SeqCst);
                peak.fetch_max(active.fetch_add(1, SeqCst) + 1, SeqCst);
                sleep(ms(100)).await;
                active.fetch_sub(1, SeqCst);
                result
            };
            Job { source, fetch: fetch.boxed() }
        };
        run(LyricsSource::ALL.into_iter().map(|s| job(s, missing())).collect(), LENGTH, None).await;
        assert_eq!((peak.load(SeqCst), started.load(SeqCst)), (MAX_PARALLEL, 7));
        started.store(0, SeqCst);
        run(LyricsSource::ALL.into_iter().map(|s| job(s, found(s))).collect(), LENGTH, None).await;
        assert!(started.load(SeqCst) <= MAX_PARALLEL + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn errors_and_other_recordings() {
        let mut other = found(LyricsPlus).unwrap();
        other.recording = Some(Duration::from_secs(300));
        let race = run(vec![after(Spotify, 10, Err(LyricsError::Failed("HTTP 500".into()))), after(LyricsPlus, 20, Ok(other))], LENGTH, None).await;
        assert_eq!(race.misses, vec![(Spotify, Outcome::Failed("HTTP 500".into())), (LyricsPlus, Outcome::NotFound)]);
    }

    fn timed(source: LyricsSource, word: bool, length: u64) -> Result<Lyrics, LyricsError> {
        let mut line = LyricLine::new(ms(1_000), "Copper rain".into());
        line.words = Some(vec![(ms(1_000), "Copper ".into()), (ms(1_400), "rain".into())]);
        line.words_timed = word;
        Ok(Lyrics { synced: true, lines: vec![line], recording: Some(Duration::from_secs(length)), ..Lyrics::empty(source) })
    }

    /// Runs with [`Improve`]; also returns the source shown early and how long it took.
    async fn improving(jobs: Vec<Job<'_>>, have: Option<SyncLevel>) -> (Race, Option<(LyricsSource, Duration)>, Duration) {
        let begin = Instant::now();
        let early = Cell::new(None);
        let race = run(jobs, LENGTH, Some(Improve { have, early: &|l| early.set(Some((l.source, begin.elapsed()))) })).await;
        (race, early.get(), begin.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn word_times_replace_the_first_lyrics() {
        let jobs = vec![after(Spotify, 200, found(Spotify)), hangs(LyricsPlus), after(Kugou, 1_500, timed(Kugou, true, 181))];
        let (race, early, took) = improving(jobs, None).await;
        assert_eq!(early, Some((Spotify, ms(200))), "shown without waiting");
        assert!(!race.shown && race.winner.unwrap().source == Kugou);
        assert!(took < ms(1_600), "word times end the search");
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_lyrics_stay_when_nothing_better_comes() {
        // line times, another recording, and a source that says nothing
        let jobs = vec![after(Spotify, 200, found(Spotify)), hangs(LyricsPlus), after(Lrclib, 300, timed(Lrclib, false, 180)), after(Kugou, 400, timed(Kugou, true, 190))];
        let (race, early, took) = improving(jobs, None).await;
        assert!(race.shown && early.is_some() && race.winner.unwrap().source == Spotify);
        assert!(took <= ms(3_100));
        assert!(race.misses.contains(&(LyricsPlus, Outcome::NoAnswer)));
        // already timed by word: nothing to wait for
        let (race, early, took) = improving(vec![after(Spotify, 200, timed(Spotify, true, 180)), hangs(LyricsPlus)], None).await;
        assert!(!race.shown && early.is_none() && race.winner.is_some() && took < ms(300));
    }

    #[tokio::test(start_paused = true)]
    async fn improving_what_was_cached() {
        let (race, early, _) = improving(vec![after(LyricsPlus, 200, timed(LyricsPlus, false, 180)), after(Kugou, 300, missing())], Some(SyncLevel::Line)).await;
        assert!(race.winner.is_none() && early.is_none());
        let (race, early, _) = improving(vec![after(LyricsPlus, 200, timed(LyricsPlus, true, 180))], Some(SyncLevel::Line)).await;
        assert!(race.winner.unwrap().source == LyricsPlus && early.is_none());
        // plain text improves with line times too
        let (race, ..) = improving(vec![after(Lrclib, 200, timed(Lrclib, false, 180))], Some(SyncLevel::Unsynced)).await;
        assert!(race.winner.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_length_does_not_replace() {
        let mut unknown = timed(LyricsPlus, true, 180).unwrap();
        unknown.recording = None;
        let (race, ..) = improving(vec![after(Spotify, 100, found(Spotify)), after(LyricsPlus, 200, Ok(unknown))], None).await;
        assert_eq!(race.winner.unwrap().source, Spotify);
    }
}
