//! Local order of the playlist sidebar. Spotify's Web API can't reorder the library, so the
//! "Recent" and "Custom" orders live only on disk here (`~/.cache/psst-tui/`).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::env;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Serialize};

/// The liked-songs pseudo playlist: always first, never moved.
pub const LIKED_URI: &str = "collection";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortMode {
    /// the rootlist order, as Spotify returns it
    Spotify,
    /// last played first
    Recent,
    /// dragged by hand
    Custom,
}

impl SortMode {
    pub const ALL: [SortMode; 3] = [SortMode::Spotify, SortMode::Recent, SortMode::Custom];

    pub fn as_setting(self) -> &'static str {
        match self {
            SortMode::Spotify => "spotify",
            SortMode::Recent => "recent",
            SortMode::Custom => "custom",
        }
    }

    /// Unknown values fall back to the default, `Recent`.
    pub fn from_setting(value: &str) -> Self {
        SortMode::ALL.into_iter().find(|m| m.as_setting() == value).unwrap_or(SortMode::Recent)
    }
}

/// When each playlist last had a queue loaded from it, in seconds since the epoch.
pub type Recents = HashMap<String, u64>;

fn cache_path(name: &str) -> String {
    let dir = format!("{}/.cache/psst-tui", env::var("HOME").unwrap_or_default());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}/{name}")
}

pub(crate) fn load_json<T: DeserializeOwned + Default>(name: &str) -> T {
    std::fs::read_to_string(cache_path(name)).ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

pub(crate) fn save_json<T: Serialize>(name: &str, value: &T) {
    let Ok(json) = serde_json::to_string(value) else { return };
    let path = cache_path(name);
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

const RECENTS_FILE: &str = "playlist-recents.json";
const ORDER_FILE: &str = "playlist-order.json";

pub fn load_recents() -> Recents {
    load_json(RECENTS_FILE)
}

pub fn save_recents(recents: &Recents) {
    save_json(RECENTS_FILE, recents);
}

/// Marks `uri` as played now.
pub fn touch(recents: &mut Recents, uri: &str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    recents.insert(uri.to_string(), now);
}

/// The custom order, as playlist URIs.
pub fn load_custom() -> Vec<String> {
    load_json(ORDER_FILE)
}

pub fn save_custom(order: &[String]) {
    save_json(ORDER_FILE, &order);
}

/// Display order of `uris` (given in Spotify order) as indices into it. Liked songs always
/// comes first. Custom: playlists missing from `custom` (new ones) go at the end in Spotify
/// order, and entries of `custom` that no longer exist are ignored. Recent: never-played
/// playlists keep the Spotify order after the played ones.
pub fn arrange<S: AsRef<str>>(uris: &[S], mode: SortMode, recents: &Recents, custom: &[String]) -> Vec<usize> {
    let (mut liked, mut rest): (Vec<usize>, Vec<usize>) = (0..uris.len()).partition(|&i| uris[i].as_ref() == LIKED_URI);
    match mode {
        SortMode::Spotify => {}
        // stable: ties (and never played, 0) keep the Spotify order
        SortMode::Recent => rest.sort_by_key(|&i| std::cmp::Reverse(recents.get(uris[i].as_ref()).copied().unwrap_or(0))),
        SortMode::Custom => {
            let position: HashMap<&str, usize> = custom.iter().enumerate().map(|(p, uri)| (uri.as_str(), p)).collect();
            rest.sort_by_key(|&i| position.get(uris[i].as_ref()).copied().unwrap_or(usize::MAX));
        }
    }
    liked.append(&mut rest);
    liked
}

/// Moves `item` so it ends up in front of what is now at `slot` (`order.len()` = at the end).
pub fn move_to<T: Borrow<Q>, Q: PartialEq + ?Sized>(order: &mut Vec<T>, item: &Q, slot: usize) {
    let Some(from) = order.iter().position(|i| i.borrow() == item) else { return };
    let moved = order.remove(from);
    let slot = if slot > from { slot - 1 } else { slot }.min(order.len());
    order.insert(slot, moved);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names<'a>(uris: &[&'a str], order: &[usize]) -> Vec<&'a str> {
        order.iter().map(|&i| uris[i]).collect()
    }

    const URIS: [&str; 5] = ["collection", "p:a", "p:b", "p:c", "p:d"];

    #[test]
    fn spotify_keeps_rootlist_order() {
        let order = arrange(&URIS, SortMode::Spotify, &Recents::new(), &[]);
        assert_eq!(names(&URIS, &order), URIS);
    }

    #[test]
    fn recent_puts_last_played_first_and_liked_stays_on_top() {
        let recents: Recents = [("p:c", 30), ("p:a", 10), ("p:d", 20), ("collection", 99)]
            .into_iter()
            .map(|(u, t)| (u.to_string(), t))
            .collect();
        let order = arrange(&URIS, SortMode::Recent, &recents, &[]);
        assert_eq!(names(&URIS, &order), ["collection", "p:c", "p:d", "p:a", "p:b"]);
    }

    #[test]
    fn custom_appends_new_and_ignores_gone() {
        let custom: Vec<String> = ["p:d", "p:gone", "p:b"].iter().map(|s| s.to_string()).collect();
        let order = arrange(&URIS, SortMode::Custom, &Recents::new(), &custom);
        assert_eq!(names(&URIS, &order), ["collection", "p:d", "p:b", "p:a", "p:c"]);
    }

    #[test]
    fn liked_first_even_if_not_first_in_input() {
        let uris = ["p:a", "collection", "p:b"];
        let order = arrange(&uris, SortMode::Custom, &Recents::new(), &["p:b".to_string()]);
        assert_eq!(names(&uris, &order), ["collection", "p:b", "p:a"]);
    }

    #[test]
    fn move_to_slots() {
        let base: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        let moved = |uri, slot| {
            let mut v = base.clone();
            move_to(&mut v, uri, slot);
            v.join("")
        };
        assert_eq!(moved("a", 0), "abcd");
        assert_eq!(moved("a", 1), "abcd");
        assert_eq!(moved("a", 2), "bacd");
        assert_eq!(moved("a", 4), "bcda");
        assert_eq!(moved("d", 0), "dabc");
        assert_eq!(moved("c", 1), "acbd");
        assert_eq!(moved("x", 0), "abcd");
        assert_eq!(moved("b", 99), "acdb");
    }

    #[test]
    fn sort_mode_setting_roundtrip() {
        for mode in SortMode::ALL {
            assert_eq!(SortMode::from_setting(mode.as_setting()), mode);
        }
        assert_eq!(SortMode::from_setting("bogus"), SortMode::Recent);
    }
}
