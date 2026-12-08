//! Shuffle with memory: tracks heard in the current cycle go to the end (oldest first), the
//! rest are shuffled with tracks by the same artist kept apart where possible.

use std::collections::{HashMap, VecDeque};

use rand::{seq::SliceRandom, Rng};

/// What the shuffle knows about one queue item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShuffleHint {
    /// when it was last heard in the current cycle (any increasing clock); `None` = not yet
    pub last_played: Option<u64>,
    /// same value = same artist
    pub artist: u64,
}

/// Play order of `hints.len()` items. `start` (the track picked by hand) plays first;
/// without one, the order starts with a track not heard yet. Then come the unheard tracks,
/// shuffled and spread by artist, and last the heard ones from the oldest to the newest.
pub fn smart_order<R: Rng + ?Sized>(start: Option<usize>, hints: &[ShuffleHint], rng: &mut R) -> Vec<usize> {
    let start = start.filter(|&s| s < hints.len());
    let others = (0..hints.len()).filter(|&i| Some(i) != start);
    let (mut fresh, mut heard): (Vec<usize>, Vec<usize>) = others.partition(|&i| hints[i].last_played.is_none());
    fresh.shuffle(rng);
    // stable: equal times keep their position
    heard.sort_by_key(|&i| hints[i].last_played);

    let mut order = Vec::with_capacity(hints.len());
    order.extend(start);
    spread_artists(&mut order, fresh, hints);
    order.extend(heard);
    order
}

/// Appends `items` in their (shuffled) order, except that each pick skips to the next
/// track by an artist other than the previous one. When one artist makes up half of what
/// is left, it goes next, so it never ends bunched up at the end when a spread exists.
fn spread_artists(order: &mut Vec<usize>, items: Vec<usize>, hints: &[ShuffleHint]) {
    let mut counts: HashMap<u64, usize> = HashMap::new();
    for &i in &items {
        *counts.entry(hints[i].artist).or_default() += 1;
    }
    let mut pending: VecDeque<usize> = items.into();
    while !pending.is_empty() {
        let previous = order.last().map(|&i| hints[i].artist);
        let (&busiest, &most) = counts.iter().max_by_key(|&(_, n)| *n).expect("pending not empty");
        let wanted = |artist: u64| {
            if 2 * most >= pending.len() && Some(busiest) != previous {
                artist == busiest
            } else {
                Some(artist) != previous
            }
        };
        let pick = pending.iter().position(|&i| wanted(hints[i].artist)).unwrap_or(0);
        let item = pending.remove(pick).expect("pick in range");
        let artist = hints[item].artist;
        match counts.get_mut(&artist) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                counts.remove(&artist);
            }
        }
        order.push(item);
    }
}

#[cfg(test)]
mod tests {
    use rand::{rngs::StdRng, SeedableRng};

    use super::*;

    fn fresh(artist: u64) -> ShuffleHint {
        ShuffleHint { last_played: None, artist }
    }

    fn is_permutation(order: &[usize], n: usize) -> bool {
        let mut sorted = order.to_vec();
        sorted.sort_unstable();
        sorted == (0..n).collect::<Vec<_>>()
    }

    #[test]
    fn no_repeats_and_start_first() {
        let hints: Vec<_> = (0..50).map(|i| fresh(i % 7)).collect();
        for seed in 0..20 {
            let order = smart_order(Some(13), &hints, &mut StdRng::seed_from_u64(seed));
            assert!(is_permutation(&order, hints.len()));
            assert_eq!(order[0], 13);
        }
    }

    #[test]
    fn heard_tracks_go_last_oldest_first() {
        let mut hints: Vec<_> = (0..10).map(|i| fresh(i)).collect();
        hints[2].last_played = Some(300);
        hints[5].last_played = Some(100);
        hints[7].last_played = Some(200);
        let order = smart_order(Some(0), &hints, &mut StdRng::seed_from_u64(1));
        assert!(is_permutation(&order, 10));
        assert_eq!(&order[7..], &[5, 7, 2]);
    }

    #[test]
    fn free_start_begins_with_an_unheard_track() {
        let mut hints: Vec<_> = (0..6).map(|i| fresh(i)).collect();
        for h in &mut hints[..5] {
            h.last_played = Some(1);
        }
        let order = smart_order(None, &hints, &mut StdRng::seed_from_u64(3));
        assert_eq!(order[0], 5);
    }

    #[test]
    fn same_artist_kept_apart_when_possible() {
        // three artists, balanced: a perfect spread exists
        let hints: Vec<_> = (0..30).map(|i| fresh(i % 3)).collect();
        for seed in 0..20 {
            let order = smart_order(None, &hints, &mut StdRng::seed_from_u64(seed));
            let adjacent = order.windows(2).filter(|w| hints[w[0]].artist == hints[w[1]].artist).count();
            assert_eq!(adjacent, 0, "seed {seed}: {order:?}");
        }
    }

    #[test]
    fn unbalanced_artists_still_spread() {
        // 6 by one artist among 12: possible only by alternating it with the rest
        let hints: Vec<_> = (0..12).map(|i| fresh(if i < 6 { 0 } else { i })).collect();
        for seed in 0..20 {
            let order = smart_order(None, &hints, &mut StdRng::seed_from_u64(seed));
            assert!(order.windows(2).all(|w| hints[w[0]].artist != hints[w[1]].artist), "seed {seed}: {order:?}");
        }
    }

    #[test]
    fn one_artist_dominating_still_plays_everything() {
        let hints: Vec<_> = (0..20).map(|i| fresh(if i < 18 { 0 } else { i })).collect();
        let order = smart_order(None, &hints, &mut StdRng::seed_from_u64(9));
        assert!(is_permutation(&order, 20));
    }
}
