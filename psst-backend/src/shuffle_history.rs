//! Shuffle memory: which tracks of each playlist were heard (≥30 s) in the current cycle,
//! in `~/.cache/psst-tui/shuffle-history.json` as `{playlist_uri: {track_uri: unix_secs}}`.
//! Heard tracks go to the end of the next shuffle; once the whole playlist was heard the
//! cycle starts over.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use psst_core::player::shuffle::ShuffleHint;

use crate::playback::QueueTrack;
use crate::playlist_order::{load_json, save_json};

const FILE: &str = "shuffle-history.json";

/// When each track of one playlist was heard this cycle, in seconds since the epoch.
pub type Heard = HashMap<String, u64>;
pub type History = HashMap<String, Heard>;

/// A track counts as heard after this long, or half its length if shorter.
pub const HEARD_AFTER: Duration = Duration::from_secs(30);

pub fn heard_threshold(duration: Duration) -> Duration {
    if duration.is_zero() {
        HEARD_AFTER
    } else {
        HEARD_AFTER.min(duration / 2)
    }
}

pub fn load() -> History {
    load_json(FILE)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Saves that `track` of `playlist` was just heard.
pub fn record(playlist: &str, track: &str) {
    let mut history = load();
    history.entry(playlist.to_string()).or_default().insert(track.to_string(), now());
    save_json(FILE, &history);
}

/// The shuffle hints for a queue of `playlist` (one per track, in order), starting a new
/// cycle on disk when every track was heard.
pub fn hints_for(playlist: &str, tracks: &[QueueTrack]) -> Vec<ShuffleHint> {
    let mut history = load();
    let heard = history.entry(playlist.to_string()).or_default();
    if new_cycle(heard, tracks) {
        save_json(FILE, &history);
    }
    let heard = history.get(playlist);
    tracks.iter().map(|t| hint(t, heard)).collect()
}

/// Hints without history, for queues outside a playlist: only the artist spreading.
pub fn artist_hints(tracks: &[QueueTrack]) -> Vec<ShuffleHint> {
    tracks.iter().map(|t| hint(t, None)).collect()
}

fn hint(track: &QueueTrack, heard: Option<&Heard>) -> ShuffleHint {
    ShuffleHint {
        last_played: heard.and_then(|h| h.get(&track.uri).copied()),
        artist: artist_key(track),
    }
}

/// The first artist (by uri, else by name), or the track itself when unknown.
fn artist_key(track: &QueueTrack) -> u64 {
    let key = track
        .artist_uris
        .first()
        .filter(|u| !u.is_empty())
        .or(track.artists.first().filter(|a| !a.is_empty()))
        .unwrap_or(&track.uri);
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

/// When every track of the queue was heard, forgets them all but the most recent quarter
/// (so those don't come right back) and returns true.
fn new_cycle(heard: &mut Heard, tracks: &[QueueTrack]) -> bool {
    if tracks.is_empty() || !tracks.iter().all(|t| heard.contains_key(&t.uri)) {
        return false;
    }
    let mut times: Vec<(u64, &str)> = tracks.iter().map(|t| (heard[&t.uri], t.uri.as_str())).collect();
    times.sort_unstable_by(|a, b| b.cmp(a));
    let keep = tracks.len() / 4;
    let forget: Vec<String> = times[keep..].iter().map(|(_, uri)| uri.to_string()).collect();
    for uri in forget {
        heard.remove(&uri);
    }
    true
}

#[cfg(test)]
mod tests {
    use psst_core::player::shuffle::smart_order;
    use rand::{rngs::StdRng, SeedableRng};

    use super::*;

    fn track(n: usize, artist: usize) -> QueueTrack {
        QueueTrack {
            uri: format!("spotify:track:invented{n}"),
            title: format!("Invented song {n}"),
            artists: vec![format!("Made-up band {artist}")],
            ..QueueTrack::default()
        }
    }

    fn hints(heard: &Heard, tracks: &[QueueTrack]) -> Vec<ShuffleHint> {
        tracks.iter().map(|t| hint(t, Some(heard))).collect()
    }

    /// Plays `count` tracks of a fresh shuffle, as a session would, recording them.
    fn session(heard: &mut Heard, tracks: &[QueueTrack], count: usize, clock: &mut u64, seed: u64) -> Vec<String> {
        new_cycle(heard, tracks);
        let order = smart_order(None, &hints(heard, tracks), &mut StdRng::seed_from_u64(seed));
        let mut played = Vec::new();
        for &i in order.iter().take(count) {
            *clock += 1;
            heard.insert(tracks[i].uri.clone(), *clock);
            played.push(tracks[i].uri.clone());
        }
        played
    }

    #[test]
    fn no_repeats_within_a_cycle() {
        let tracks: Vec<_> = (0..40).map(|n| track(n, n % 9)).collect();
        let mut heard = Heard::new();
        let mut clock = 0;
        // ten short sessions of 4 tracks cover the playlist exactly once
        let mut cycle = Vec::new();
        for seed in 0..10 {
            cycle.extend(session(&mut heard, &tracks, 4, &mut clock, seed));
        }
        let mut unique = cycle.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), tracks.len(), "a track repeated before the cycle ended");
    }

    #[test]
    fn recent_tracks_go_last_oldest_first() {
        let tracks: Vec<_> = (0..10).map(|n| track(n, n)).collect();
        let mut heard = Heard::new();
        heard.insert(tracks[4].uri.clone(), 50);
        heard.insert(tracks[1].uri.clone(), 10);
        heard.insert(tracks[8].uri.clone(), 30);
        let order = smart_order(Some(0), &hints(&heard, &tracks), &mut StdRng::seed_from_u64(2));
        assert_eq!(&order[7..], &[1, 8, 4]);
    }

    #[test]
    fn cycle_restarts_keeping_the_latest_quarter() {
        let tracks: Vec<_> = (0..8).map(|n| track(n, n)).collect();
        let mut heard: Heard = tracks.iter().enumerate().map(|(i, t)| (t.uri.clone(), i as u64)).collect();
        heard.insert("spotify:track:elsewhere".into(), 3);
        assert!(new_cycle(&mut heard, &tracks));
        // the two most recent stay, so they don't start the new cycle; other tracks untouched
        let mut left: Vec<_> = heard.keys().cloned().collect();
        left.sort();
        assert_eq!(left, ["spotify:track:elsewhere", "spotify:track:invented6", "spotify:track:invented7"]);
        assert!(!new_cycle(&mut heard, &tracks));
    }

    #[test]
    fn same_artist_spread_in_a_real_queue() {
        let tracks: Vec<_> = (0..24).map(|n| track(n, n % 4)).collect();
        let hints = artist_hints(&tracks);
        let order = smart_order(Some(5), &hints, &mut StdRng::seed_from_u64(7));
        assert_eq!(order[0], 5);
        assert!(order.windows(2).all(|w| hints[w[0]].artist != hints[w[1]].artist));
    }

    #[test]
    fn threshold_is_half_for_short_tracks() {
        assert_eq!(heard_threshold(Duration::from_secs(40)), Duration::from_secs(20));
        assert_eq!(heard_threshold(Duration::from_secs(200)), HEARD_AFTER);
        assert_eq!(heard_threshold(Duration::ZERO), HEARD_AFTER);
    }
}
