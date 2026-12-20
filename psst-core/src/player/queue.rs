use rand::prelude::SliceRandom;

use super::{
    shuffle::{smart_order, ShuffleHint},
    PlaybackItem,
};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueBehavior {
    #[default]
    Sequential,
    Random,
    LoopTrack,
    LoopAll,
}

pub struct Queue {
    items: Vec<PlaybackItem>,
    user_items: Vec<PlaybackItem>,
    position: usize,
    user_items_position: usize,
    positions: Vec<usize>,
    behavior: QueueBehavior,
    /// one per item when set; empty = plain shuffle
    hints: Vec<ShuffleHint>,
    /// hints for the next `fill`, with its `free_start`
    pending_hints: Option<(Vec<ShuffleHint>, bool)>,
}

impl Queue {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            user_items: Vec::new(),
            position: 0,
            user_items_position: 0,
            positions: Vec::new(),
            behavior: QueueBehavior::default(),
            hints: Vec::new(),
            pending_hints: None,
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.positions.clear();
        self.position = 0;
    }

    pub fn fill(&mut self, items: Vec<PlaybackItem>, position: usize) {
        self.positions.clear();
        // hints only apply to the queue they were made for
        let (hints, free_start) = match self.pending_hints.take() {
            Some((hints, free_start)) if hints.len() == items.len() => (hints, free_start),
            _ => (Vec::new(), false),
        };
        self.hints = hints;
        self.items = items;
        self.position = position;
        if free_start && self.behavior == QueueBehavior::Random && !self.hints.is_empty() {
            let order = smart_order(None, &self.hints, &mut rand::rng());
            self.position = order[0];
        }
        self.compute_positions();
    }

    /// Shuffle with memory for the next [`Queue::fill`]; see [`super::shuffle`].
    pub fn set_shuffle_hints(&mut self, hints: Vec<ShuffleHint>, free_start: bool) {
        self.pending_hints = Some((hints, free_start));
    }

    pub fn add(&mut self, item: PlaybackItem) {
        self.user_items.push(item);
    }

    fn handle_added_queue(&mut self) {
        if self.user_items.len() > self.user_items_position {
            self.items.insert(
                self.positions.len(),
                self.user_items[self.user_items_position],
            );
            self.positions
                .insert(self.position + 1, self.positions.len());
            self.user_items_position += 1;
        }
    }

    pub fn set_behaviour(&mut self, behavior: QueueBehavior) {
        self.behavior = behavior;
        self.compute_positions();
    }

    fn compute_positions(&mut self) {
        // In the case of switching away from shuffle, the position should be set back to
        // where it appears in the actual playlist order.
        let playlist_position = if self.positions.len() > 1 {
            self.positions[self.position]
        } else {
            self.position
        };
        // Start with an ordered 1:1 mapping.
        self.positions = (0..self.items.len()).collect();

        if let QueueBehavior::Random = self.behavior {
            if self.hints.len() == self.items.len() && !self.hints.is_empty() {
                // the current track first, then unheard tracks spread by artist, heard ones last
                self.positions = smart_order(Some(playlist_position), &self.hints, &mut rand::rng());
                self.position = 0;
                return;
            }
            // Swap the current position with the first item, so we will start from the
            // beginning, with the full queue ahead of us.  Then shuffle the rest of the
            // items and set the position to 0.
            if self.positions.len() > 1 {
                self.positions.swap(0, self.position);
                self.positions[1..].shuffle(&mut rand::rng());
            }
            self.position = 0;
        } else {
            self.position = playlist_position;
        }
    }

    /// Las próximas `limit` pistas en el orden en que van a sonar (respeta
    /// el orden mezclado de aleatorio y la vuelta al principio de repetir
    /// lista). No incluye `user_items` (no los usa psst-egui).
    pub fn upcoming(&self, limit: usize) -> Vec<PlaybackItem> {
        let after = self.positions.iter().skip(self.position + 1);
        let wrapped = self.positions.iter().take(self.position);
        let order: Box<dyn Iterator<Item = &usize>> = match self.behavior {
            QueueBehavior::LoopAll => Box::new(after.chain(wrapped)),
            _ => Box::new(after),
        };
        order.take(limit).filter_map(|&i| self.items.get(i).copied()).collect()
    }

    /// Avanza `count` pistas de una (1 = la siguiente) — el elemento
    /// `count - 1` de `upcoming`, sin rebarajar la cola.
    pub fn skip_ahead(&mut self, count: usize) {
        self.position = match self.behavior {
            QueueBehavior::LoopAll if !self.items.is_empty() => (self.position + count) % self.items.len(),
            _ => self.position + count,
        };
    }

    pub fn skip_to_previous(&mut self) {
        self.position = self.previous_position();
    }

    pub fn skip_to_next(&mut self) {
        self.handle_added_queue();
        self.position = self.next_position();
    }

    pub fn skip_to_following(&mut self) {
        self.handle_added_queue();
        self.position = self.following_position();
    }

    pub fn get_current(&self) -> Option<&PlaybackItem> {
        let position = self.positions.get(self.position).copied()?;
        self.items.get(position)
    }

    pub fn get_following(&self) -> Option<&PlaybackItem> {
        if let Some(added) = self.user_items.get(self.user_items_position) {
            return Some(added);
        }
        if self.items.is_empty() {
            return None;
        }
        let position = self.positions.get(self.following_position()).copied()?;
        self.items.get(position)
    }

    fn previous_position(&self) -> usize {
        match self.behavior {
            QueueBehavior::Sequential
            | QueueBehavior::Random
            | QueueBehavior::LoopTrack
            | QueueBehavior::LoopAll => self.position.saturating_sub(1),
        }
    }

    fn next_position(&self) -> usize {
        match self.behavior {
            QueueBehavior::Sequential | QueueBehavior::Random | QueueBehavior::LoopTrack => {
                self.position + 1
            }
            QueueBehavior::LoopAll => (self.position + 1) % self.items.len(),
        }
    }

    fn following_position(&self) -> usize {
        match self.behavior {
            QueueBehavior::Sequential | QueueBehavior::Random => self.position + 1,
            QueueBehavior::LoopTrack => self.position,
            QueueBehavior::LoopAll => (self.position + 1) % self.items.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::normalize::NormalizationLevel,
        item_id::{ItemId, ItemIdType},
    };

    fn items(n: usize) -> Vec<PlaybackItem> {
        (0..n)
            .map(|i| PlaybackItem {
                item_id: ItemId::from_base16(&format!("{i:032x}"), ItemIdType::Track).unwrap(),
                norm_level: NormalizationLevel::None,
            })
            .collect()
    }

    fn hints(heard: &[usize], n: usize) -> Vec<ShuffleHint> {
        (0..n)
            .map(|i| ShuffleHint {
                last_played: heard.iter().position(|&h| h == i).map(|p| p as u64),
                artist: i as u64,
            })
            .collect()
    }

    fn current(queue: &Queue) -> PlaybackItem {
        *queue.get_current().unwrap()
    }

    #[test]
    fn picked_track_first_and_heard_ones_last() {
        let all = items(10);
        let mut queue = Queue::new();
        queue.set_behaviour(QueueBehavior::Random);
        queue.set_shuffle_hints(hints(&[2, 6], 10), false);
        queue.fill(all.clone(), 4);
        assert_eq!(current(&queue), all[4]);
        let upcoming = queue.upcoming(50);
        assert_eq!(upcoming.len(), 9);
        assert_eq!(&upcoming[7..], &[all[2], all[6]]);
    }

    #[test]
    fn free_start_avoids_heard_tracks() {
        let all = items(5);
        let mut queue = Queue::new();
        queue.set_behaviour(QueueBehavior::Random);
        queue.set_shuffle_hints(hints(&[0, 1, 2, 3], 5), true);
        queue.fill(all.clone(), 0);
        assert_eq!(current(&queue), all[4]);
    }

    #[test]
    fn switching_behaviour_keeps_the_current_track() {
        let all = items(8);
        let mut queue = Queue::new();
        queue.set_shuffle_hints(hints(&[], 8), false);
        queue.fill(all.clone(), 3);
        queue.set_behaviour(QueueBehavior::Random);
        assert_eq!(current(&queue), all[3]);
        queue.skip_ahead(2);
        let playing = current(&queue);
        queue.set_behaviour(QueueBehavior::Sequential);
        assert_eq!(current(&queue), playing);
        let at = all.iter().position(|i| *i == playing).unwrap();
        assert_eq!(queue.upcoming(50), all[at + 1..].to_vec());
    }

    #[test]
    fn following_is_the_next_track() {
        let all = items(3);
        let mut queue = Queue::new();
        assert!(queue.get_following().is_none());
        queue.fill(all.clone(), 1);
        assert_eq!(queue.get_following(), Some(&all[2]));
        queue.skip_to_following();
        assert_eq!(queue.get_following(), None);
        queue.set_behaviour(QueueBehavior::LoopAll);
        assert_eq!(queue.get_following(), Some(&all[0]));
        queue.set_behaviour(QueueBehavior::LoopTrack);
        assert_eq!(queue.get_following(), Some(&all[2]));
    }

    #[test]
    fn hints_for_another_queue_are_ignored() {
        let mut queue = Queue::new();
        queue.set_behaviour(QueueBehavior::Random);
        queue.set_shuffle_hints(hints(&[], 3), true);
        queue.fill(items(6), 1);
        assert_eq!(current(&queue), items(6)[1]);
        assert_eq!(queue.upcoming(50).len(), 5);
    }
}
