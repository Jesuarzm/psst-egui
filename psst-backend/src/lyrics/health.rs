//! Which sources to leave alone for a while: the ones that asked for it (429) and the ones
//! that keep failing, so they don't slow down every song.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use super::LyricsSource;

/// Failures in a row before a pause.
const MAX_STRIKES: u32 = 3;
const STRIKES_PAUSE: Duration = Duration::from_secs(5 * 60);
/// A source that fails again right after a pause gets one twice as long, up to this.
const MAX_STRIKES_PAUSE: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
pub(super) struct Health {
    strikes: HashMap<LyricsSource, u32>,
    /// pauses in a row, without an answer in between
    pauses: HashMap<LyricsSource, u32>,
    failing: HashMap<LyricsSource, Instant>,
    rate_limited: HashMap<LyricsSource, Instant>,
}

/// The state shared by every search of this session.
pub(super) fn health() -> MutexGuard<'static, Health> {
    static HEALTH: OnceLock<Mutex<Health>> = OnceLock::new();
    HEALTH.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

impl Health {
    /// `retry`: the user asked again, so sources paused for failing get another chance.
    /// A 429 is always respected.
    pub fn paused(&self, source: LyricsSource, retry: bool, now: Instant) -> bool {
        let active = |pauses: &HashMap<LyricsSource, Instant>| pauses.get(&source).is_some_and(|until| *until > now);
        active(&self.rate_limited) || (!retry && active(&self.failing))
    }

    pub fn forget(&mut self, source: LyricsSource) {
        self.strikes.remove(&source);
        self.pauses.remove(&source);
        self.failing.remove(&source);
        self.rate_limited.remove(&source);
    }

    pub fn rate_limited(&mut self, source: LyricsSource, pause: Duration, now: Instant) {
        self.rate_limited.insert(source, now + pause);
    }

    /// After a search. When nobody answered, the problem is the connection: no strikes.
    pub fn record(&mut self, answered: &[LyricsSource], failed: &[LyricsSource], now: Instant) {
        for source in answered {
            self.strikes.remove(source);
            self.pauses.remove(source);
            self.failing.remove(source);
        }
        if answered.is_empty() {
            return;
        }
        for &source in failed {
            let strikes = self.strikes.entry(source).or_default();
            *strikes += 1;
            let pauses = self.pauses.entry(source).or_default();
            if *strikes >= MAX_STRIKES || *pauses > 0 {
                *strikes = 0;
                let pause = (STRIKES_PAUSE * 2u32.pow((*pauses).min(8))).min(MAX_STRIKES_PAUSE);
                *pauses += 1;
                self.failing.insert(source, now + pause);
                log::warn!("lyrics: {} keeps failing, paused for {} min", source.label(), pause.as_secs() / 60);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LyricsSource::{Lrclib, LyricsPlus};

    #[test]
    fn three_failures_in_a_row_pause_a_source() {
        let (mut h, now) = (Health::default(), Instant::now());
        h.record(&[Lrclib], &[LyricsPlus], now);
        h.record(&[Lrclib], &[LyricsPlus], now);
        // an answer in between starts the count again
        h.record(&[Lrclib, LyricsPlus], &[], now);
        h.record(&[Lrclib], &[LyricsPlus], now);
        h.record(&[Lrclib], &[LyricsPlus], now);
        assert!(!h.paused(LyricsPlus, false, now));
        h.record(&[Lrclib], &[LyricsPlus], now);
        assert!(h.paused(LyricsPlus, false, now) && !h.paused(Lrclib, false, now));
        assert!(!h.paused(LyricsPlus, true, now), "the retry button asks it again");
        assert!(!h.paused(LyricsPlus, false, now + STRIKES_PAUSE));
    }

    #[test]
    fn a_source_that_stays_down_is_paused_for_longer() {
        let (mut h, mut now) = (Health::default(), Instant::now());
        for _ in 0..3 {
            h.record(&[Lrclib], &[LyricsPlus], now);
        }
        now += STRIKES_PAUSE;
        // one failure is enough this time
        h.record(&[Lrclib], &[LyricsPlus], now);
        assert!(h.paused(LyricsPlus, false, now + STRIKES_PAUSE) && !h.paused(LyricsPlus, false, now + STRIKES_PAUSE * 2));
        for _ in 0..20 {
            now += MAX_STRIKES_PAUSE;
            h.record(&[Lrclib], &[LyricsPlus], now);
        }
        assert!(!h.paused(LyricsPlus, false, now + MAX_STRIKES_PAUSE));
        // an answer clears the record
        h.record(&[LyricsPlus], &[], now);
        h.record(&[Lrclib], &[LyricsPlus], now);
        assert!(!h.paused(LyricsPlus, false, now));
    }

    #[test]
    fn being_offline_pauses_nobody() {
        let (mut h, now) = (Health::default(), Instant::now());
        for _ in 0..5 {
            h.record(&[], &[Lrclib, LyricsPlus], now);
        }
        assert!(!h.paused(LyricsPlus, false, now));
    }

    #[test]
    fn rate_limit_holds_even_on_retry() {
        let (mut h, now) = (Health::default(), Instant::now());
        h.rate_limited(Lrclib, Duration::from_secs(30), now);
        assert!(h.paused(Lrclib, true, now) && !h.paused(Lrclib, false, now + Duration::from_secs(30)));
    }
}
