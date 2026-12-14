// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::song::Song;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct QueueItem {
    pub id: u32,
    pub position: u32,
    pub song: Arc<Song>,
    /// Priority (0-255, default 0). Higher values have higher priority.
    pub priority: u8,
    /// Optional playback range (start, end) in seconds
    pub range: Option<(f64, f64)>,
    /// Custom tags attached to this queue item
    pub tags: Option<HashMap<String, String>>,
    /// Queue version at which this item was last added, repositioned or
    /// modified. `plchanges` returns only items newer than the client's
    /// version.
    pub version: u32,
}

impl Serialize for QueueItem {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("QueueItem", 7)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("position", &self.position)?;
        state.serialize_field("song", self.song.as_ref())?;
        state.serialize_field("priority", &self.priority)?;
        state.serialize_field("range", &self.range)?;
        state.serialize_field("tags", &self.tags)?;
        state.serialize_field("version", &self.version)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for QueueItem {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, MapAccess, Visitor};
        use std::fmt;

        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "lowercase")]
        enum Field {
            Id,
            Position,
            Song,
            Priority,
            Range,
            Tags,
            Version,
        }

        struct QueueItemVisitor;

        impl<'de> Visitor<'de> for QueueItemVisitor {
            type Value = QueueItem;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("struct QueueItem")
            }

            fn visit_map<V>(self, mut map: V) -> Result<QueueItem, V::Error>
            where
                V: MapAccess<'de>,
            {
                let mut id = None;
                let mut position = None;
                let mut song = None;
                let mut priority = None;
                let mut range = None;
                let mut tags = None;
                let mut version = None;

                while let Some(key) = map.next_key()? {
                    match key {
                        Field::Id => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        Field::Position => {
                            if position.is_some() {
                                return Err(de::Error::duplicate_field("position"));
                            }
                            position = Some(map.next_value()?);
                        }
                        Field::Song => {
                            if song.is_some() {
                                return Err(de::Error::duplicate_field("song"));
                            }
                            let s: Song = map.next_value()?;
                            song = Some(Arc::new(s));
                        }
                        Field::Priority => {
                            if priority.is_some() {
                                return Err(de::Error::duplicate_field("priority"));
                            }
                            priority = Some(map.next_value()?);
                        }
                        Field::Range => {
                            if range.is_some() {
                                return Err(de::Error::duplicate_field("range"));
                            }
                            range = Some(map.next_value()?);
                        }
                        Field::Tags => {
                            if tags.is_some() {
                                return Err(de::Error::duplicate_field("tags"));
                            }
                            tags = Some(map.next_value()?);
                        }
                        Field::Version => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value()?);
                        }
                    }
                }

                let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                let position = position.ok_or_else(|| de::Error::missing_field("position"))?;
                let song = song.ok_or_else(|| de::Error::missing_field("song"))?;
                let priority = priority.unwrap_or(0);
                let range = range;
                let tags = tags;
                let version = version.unwrap_or(0);

                Ok(QueueItem {
                    id,
                    position,
                    song,
                    priority,
                    range,
                    tags,
                    version,
                })
            }
        }

        deserializer.deserialize_struct(
            "QueueItem",
            &[
                "id", "position", "song", "priority", "range", "tags", "version",
            ],
            QueueItemVisitor,
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Queue {
    items: Vec<QueueItem>,
    next_id: u32,
    version: u32,
    /// Name of the last stored playlist successfully loaded into this
    /// queue (mirrors MPD's `Queue::last_loaded_playlist`, `Queue.hxx`).
    /// Empty when none has been loaded since the last `clear`.
    #[serde(default)]
    last_loaded_playlist: String,
    /// Ids of the songs already played in the current random-mode round.
    /// Stands in for MPD's shuffled `order` array: random playback walks the
    /// not-yet-played songs once, then ends (or, with `repeat`, starts a new
    /// round). Runtime-only; never persisted.
    #[serde(skip)]
    played: HashSet<u32>,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate the next queue-item id. Mirrors MPD's `IdTable`, whose
    /// counter starts at 1: id 0 is never a valid song id, and clients
    /// (libmpdclient, mpc) read a 0 `songid` as "no song". The zero guard
    /// also normalizes a queue restored from a state file written before
    /// this rule.
    fn allocate_id(&mut self) -> u32 {
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn add(&mut self, song: Song) -> u32 {
        let id = self.allocate_id();

        let position = self.items.len() as u32;
        // Embedded-cue virtual tracks (`rmpd_library::embedded_cue`) carry
        // their own persisted playback range; every other song leaves it
        // `None` (the queue item then plays the whole file).
        let range = song.range;
        self.version += 1;
        self.items.push(QueueItem {
            id,
            position,
            song: Arc::new(song),
            priority: 0, // Default priority
            range,
            tags: None, // No custom tags by default
            version: self.version,
        });
        id
    }

    pub fn delete(&mut self, position: u32) -> Option<QueueItem> {
        if (position as usize) < self.items.len() {
            let item = self.items.remove(position as usize);
            self.played.remove(&item.id);
            self.reindex();
            self.version += 1;
            self.stamp(position as usize..);
            Some(item)
        } else {
            None
        }
    }

    pub fn delete_id(&mut self, id: u32) -> Option<QueueItem> {
        if let Some(idx) = self.items.iter().position(|item| item.id == id) {
            let item = self.items.remove(idx);
            self.played.remove(&item.id);
            self.reindex();
            self.version += 1;
            self.stamp(idx..);
            Some(item)
        } else {
            None
        }
    }

    /// Delete the half-open position range `[start, end)` (clamped to the
    /// queue) with a single drain and reindex, instead of one O(n) delete per
    /// item. An empty range changes nothing (and leaves the version alone).
    pub fn delete_range(&mut self, start: u32, end: u32) {
        let len = self.items.len();
        let end = (end as usize).min(len);
        let start = start as usize;
        if start >= end {
            return;
        }
        for item in self.items.drain(start..end) {
            self.played.remove(&item.id);
        }
        self.reindex();
        self.version += 1;
        self.stamp(start..);
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.played.clear();
        self.last_loaded_playlist.clear();
        self.version += 1;
    }

    /// Name of the last stored playlist loaded into this queue via `load`,
    /// or `""` if none has been loaded since the last `clear`. Mirrors
    /// MPD's `playlist::GetLastLoadedPlaylist()`.
    pub fn last_loaded_playlist(&self) -> &str {
        &self.last_loaded_playlist
    }

    /// Record `name` as the last stored playlist loaded into this queue.
    /// Mirrors MPD's `playlist::SetLastLoadedPlaylist()`, called
    /// unconditionally once a `load` has successfully read the playlist
    /// file, regardless of how many songs ended up queued.
    pub fn set_last_loaded_playlist(&mut self, name: impl Into<String>) {
        self.last_loaded_playlist = name.into();
    }

    pub fn get(&self, position: u32) -> Option<&QueueItem> {
        self.items.get(position as usize)
    }

    pub fn get_by_id(&self, id: u32) -> Option<&QueueItem> {
        self.items.iter().find(|item| item.id == id)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn items(&self) -> &[QueueItem] {
        &self.items
    }

    /// Pick a random queue position weighted by priority, mirroring MPD's
    /// random-mode ordering ("songs with a higher priority come first").
    /// Selects uniformly among the highest-priority candidates, excluding
    /// `exclude` (typically the currently playing position). Returns `None`
    /// for an empty queue or when `exclude` is the only item.
    pub fn weighted_random_pos(&self, exclude: Option<u32>) -> Option<u32> {
        self.pick_weighted(|i, _| Some(i) != exclude)
    }

    /// Like [`Self::weighted_random_pos`], but only among the songs not yet
    /// played in the current random round (see [`Self::mark_played`]).
    pub fn weighted_unplayed_random_pos(&self, exclude: Option<u32>) -> Option<u32> {
        self.pick_weighted(|i, it| Some(i) != exclude && !self.played.contains(&it.id))
    }

    fn pick_weighted(&self, eligible: impl Fn(u32, &QueueItem) -> bool) -> Option<u32> {
        use rand::RngExt;

        let max_priority = self
            .items
            .iter()
            .enumerate()
            .filter(|(i, it)| eligible(*i as u32, it))
            .map(|(_, it)| it.priority)
            .max()?;
        let candidates: Vec<u32> = self
            .items
            .iter()
            .enumerate()
            .filter(|(i, it)| eligible(*i as u32, it) && it.priority == max_priority)
            .map(|(i, _)| i as u32)
            .collect();
        let idx = rand::rng().random_range(0..candidates.len());
        Some(candidates[idx])
    }

    /// Record that the song `id` started playing in random mode. Starting a
    /// song that was already played in this round begins a new round (the
    /// set restarts with just that song), like MPD reshuffling its order.
    pub fn mark_played(&mut self, id: u32) {
        if !self.played.insert(id) {
            self.played.clear();
            self.played.insert(id);
        }
    }

    /// Forget which songs were played in the current random round.
    pub fn clear_played(&mut self) {
        self.played.clear();
    }

    /// Whether song `id` was already played in the current random round.
    pub fn is_played(&self, id: u32) -> bool {
        self.played.contains(&id)
    }

    pub fn shuffle(&mut self) {
        use rand::rng;
        use rand::seq::SliceRandom;

        self.items.shuffle(&mut rng());
        self.reindex();
        self.version += 1;
        self.stamp(..);
    }

    pub fn shuffle_range(&mut self, start: u32, end: u32) {
        use rand::rng;
        use rand::seq::SliceRandom;

        let start_idx = start as usize;
        let end_idx = end.min(self.items.len() as u32) as usize;

        if start_idx < end_idx && end_idx <= self.items.len() {
            self.items[start_idx..end_idx].shuffle(&mut rng());
            self.reindex();
            self.version += 1;
            self.stamp(start_idx..end_idx);
        }
    }

    pub fn move_item(&mut self, from: u32, to: u32) -> bool {
        if from >= self.items.len() as u32 || to >= self.items.len() as u32 {
            return false;
        }

        let item = self.items.remove(from as usize);
        self.items.insert(to as usize, item);
        self.reindex();
        self.version += 1;
        self.stamp(from.min(to) as usize..=from.max(to) as usize);
        true
    }

    pub fn move_by_id(&mut self, id: u32, to: u32) -> bool {
        if let Some(from_idx) = self.items.iter().position(|i| i.id == id) {
            if to as usize >= self.items.len() {
                return false;
            }
            let item = self.items.remove(from_idx);
            self.items.insert(to as usize, item);
            self.reindex();
            self.version += 1;
            self.stamp(from_idx.min(to as usize)..=from_idx.max(to as usize));
            true
        } else {
            false
        }
    }

    pub fn swap(&mut self, pos1: u32, pos2: u32) -> bool {
        if pos1 >= self.items.len() as u32 || pos2 >= self.items.len() as u32 {
            return false;
        }
        self.items.swap(pos1 as usize, pos2 as usize);
        self.reindex();
        self.version += 1;
        self.stamp(pos1.min(pos2) as usize..=pos1.max(pos2) as usize);
        true
    }

    pub fn swap_by_id(&mut self, id1: u32, id2: u32) -> bool {
        let idx1 = self.items.iter().position(|i| i.id == id1);
        let idx2 = self.items.iter().position(|i| i.id == id2);

        if let (Some(i1), Some(i2)) = (idx1, idx2) {
            self.items.swap(i1, i2);
            self.reindex();
            self.version += 1;
            self.stamp(i1.min(i2)..=i1.max(i2));
            true
        } else {
            false
        }
    }

    pub fn add_at(&mut self, song: Song, position: Option<u32>) -> u32 {
        let id = self.allocate_id();

        let pos = position.unwrap_or(self.items.len() as u32);
        // See `add`'s comment: inherit the song's own persisted range.
        let range = song.range;
        let item = QueueItem {
            id,
            position: pos,
            song: Arc::new(song),
            priority: 0, // Default priority
            range,
            tags: None, // No custom tags by default
            version: 0,
        };

        let idx = (pos as usize).min(self.items.len());
        self.items.insert(idx, item);

        self.reindex();
        self.version += 1;
        self.stamp(idx..);
        id
    }

    /// Set priority for songs in the given position range
    pub fn set_priority_range(&mut self, priority: u8, ranges: &[(u32, u32)]) {
        for &(start, end) in ranges {
            let start_idx = start as usize;
            let end_idx = end.min(self.items.len() as u32) as usize;

            for idx in start_idx..end_idx {
                if idx < self.items.len() {
                    self.items[idx].priority = priority;
                }
            }
        }
        self.version += 1;
        for &(start, end) in ranges {
            self.stamp(start as usize..(end as usize).min(self.items.len()));
        }
    }

    /// Set priority for songs with the given IDs
    pub fn set_priority_ids(&mut self, priority: u8, ids: &[u32]) -> bool {
        let mut any_changed = false;
        for &id in ids {
            if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
                item.priority = priority;
                any_changed = true;
            }
        }
        if any_changed {
            self.version += 1;
            let v = self.version;
            for item in self.items.iter_mut().filter(|i| ids.contains(&i.id)) {
                item.version = v;
            }
        }
        any_changed
    }

    /// Set playback range for a song with the given ID
    ///
    /// The range is specified in seconds as (start, end).
    /// Returns true if the item was found and updated.
    pub fn set_range_by_id(&mut self, id: u32, range: Option<(f64, f64)>) -> bool {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.range = range;
            self.version += 1;
            item.version = self.version;
            true
        } else {
            false
        }
    }

    /// Add a custom tag to a queue item
    ///
    /// Returns true if the item was found and updated.
    pub fn add_tag_by_id(&mut self, id: u32, tag: String, value: String) -> bool {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            let tags = item.tags.get_or_insert_with(HashMap::new);
            tags.insert(tag, value);
            self.version += 1;
            item.version = self.version;
            true
        } else {
            false
        }
    }

    /// Clear tags from a queue item
    ///
    /// If tag is Some, clears only that tag. If None, clears all tags.
    /// Returns true if the item was found.
    pub fn clear_tags_by_id(&mut self, id: u32, tag: Option<&str>) -> bool {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            if let Some(tag_name) = tag {
                // Clear specific tag
                if let Some(tags) = &mut item.tags {
                    tags.remove(tag_name);
                    // If no tags left, remove the HashMap
                    if tags.is_empty() {
                        item.tags = None;
                    }
                }
            } else {
                // Clear all tags
                item.tags = None;
            }
            self.version += 1;
            item.version = self.version;
            true
        } else {
            false
        }
    }

    /// Mark the items in `range` as modified at the current queue version.
    fn stamp<R: std::slice::SliceIndex<[QueueItem], Output = [QueueItem]>>(&mut self, range: R) {
        let v = self.version;
        if let Some(items) = self.items.get_mut(range) {
            for item in items {
                item.version = v;
            }
        }
    }

    fn reindex(&mut self) {
        for (idx, item) in self.items.iter_mut().enumerate() {
            item.position = idx as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::create_test_song;

    #[test]
    fn test_shuffle_range() {
        let mut queue = Queue::new();

        // Add test items
        for i in 0..10 {
            let song = create_test_song(i as u64, &i.to_string());
            queue.add(song);
        }

        // Get original IDs of items 2-5
        let original_ids: Vec<u32> = (2..5).map(|i| queue.get(i).unwrap().id).collect();

        // Shuffle range 2:5
        queue.shuffle_range(2, 5);

        // Get IDs after shuffle
        let shuffled_ids: Vec<u32> = (2..5).map(|i| queue.get(i).unwrap().id).collect();

        // Check that the same IDs are still in the range (just reordered)
        assert_eq!(original_ids.len(), shuffled_ids.len());
        for id in original_ids {
            assert!(shuffled_ids.contains(&id));
        }

        // Check that items outside the range weren't affected
        assert_eq!(queue.get(0).unwrap().song.tag("title"), Some("Song 0"));
        assert_eq!(queue.get(1).unwrap().song.tag("title"), Some("Song 1"));
        assert_eq!(queue.get(5).unwrap().song.tag("title"), Some("Song 5"));
    }

    #[test]
    fn test_shuffle_range_bounds() {
        let mut queue = Queue::new();

        // Add 5 items
        for i in 0..5 {
            let song = create_test_song(i as u64, &i.to_string());
            queue.add(song);
        }

        // Test with range beyond length - should handle gracefully
        queue.shuffle_range(2, 100);

        // Should still have 5 items
        assert_eq!(queue.len(), 5);
    }

    #[test]
    fn test_weighted_random_pos_prefers_highest_priority() {
        let mut queue = Queue::new();
        for i in 0..5 {
            let song = create_test_song(i as u64, &i.to_string());
            queue.add(song);
        }
        // Give position 3 the highest priority; it must always win.
        queue.set_priority_range(200, &[(3, 4)]);

        for _ in 0..20 {
            assert_eq!(queue.weighted_random_pos(None), Some(3));
        }
    }

    #[test]
    fn test_weighted_random_pos_excludes_position() {
        let mut queue = Queue::new();
        let song = create_test_song(0, "only");
        queue.add(song);

        // Only item excluded -> no candidate.
        assert_eq!(queue.weighted_random_pos(Some(0)), None);
    }

    #[test]
    fn test_weighted_random_pos_empty_queue() {
        let queue = Queue::new();
        assert_eq!(queue.weighted_random_pos(None), None);
    }

    fn versions(queue: &Queue) -> Vec<u32> {
        queue.items().iter().map(|i| i.version).collect()
    }

    #[test]
    fn item_versions_track_only_changed_items() {
        let mut queue = Queue::new();
        for i in 0..4 {
            queue.add(create_test_song(i as u64, &i.to_string()));
        }
        let base = queue.version();

        // Priority change touches only that item.
        let id = queue.get(1).unwrap().id;
        queue.set_priority_ids(5, &[id]);
        let newer: Vec<u32> = queue
            .items()
            .iter()
            .filter(|i| i.version > base)
            .map(|i| i.position)
            .collect();
        assert_eq!(newer, vec![1]);

        // Deleting an item shifts (and so re-stamps) everything after it only.
        let base = queue.version();
        queue.delete(1);
        let newer: Vec<u32> = queue
            .items()
            .iter()
            .filter(|i| i.version > base)
            .map(|i| i.position)
            .collect();
        assert_eq!(newer, vec![1, 2]);
        assert!(versions(&queue)[0] <= base);
    }

    #[test]
    fn delete_range_removes_the_range_and_restamps_the_tail_once() {
        let mut queue = Queue::new();
        for i in 0..6 {
            queue.add(create_test_song(i as u64, &i.to_string()));
        }
        let ids: Vec<u32> = queue.items().iter().map(|i| i.id).collect();
        let base = queue.version();
        let first_version = queue.get(0).unwrap().version;

        queue.delete_range(1, 4);

        let left: Vec<u32> = queue.items().iter().map(|i| i.id).collect();
        assert_eq!(left, vec![ids[0], ids[4], ids[5]]);
        let positions: Vec<u32> = queue.items().iter().map(|i| i.position).collect();
        assert_eq!(positions, vec![0, 1, 2]);
        assert_eq!(queue.version(), base + 1, "a single version bump");
        assert_eq!(versions(&queue), vec![first_version, base + 1, base + 1]);
    }

    #[test]
    fn delete_range_clamps_and_ignores_empty_ranges() {
        let mut queue = Queue::new();
        for i in 0..3 {
            queue.add(create_test_song(i as u64, &i.to_string()));
        }
        let base = queue.version();
        queue.delete_range(2, 2);
        queue.delete_range(5, 9);
        assert_eq!((queue.len(), queue.version()), (3, base));

        queue.delete_range(1, u32::MAX);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn random_round_visits_every_song_once_and_a_replay_starts_a_new_round() {
        let mut queue = Queue::new();
        for i in 0..4 {
            queue.add(create_test_song(i as u64, &i.to_string()));
        }
        let mut current = 0;
        queue.mark_played(queue.get(current).unwrap().id);
        let mut seen = vec![current];
        while let Some(next) = queue.weighted_unplayed_random_pos(Some(current)) {
            assert!(!seen.contains(&next), "no song twice in a round");
            queue.mark_played(queue.get(next).unwrap().id);
            seen.push(next);
            current = next;
        }
        assert_eq!(seen.len(), 4);

        // Starting an already-played song begins a fresh round.
        let id = queue.get(2).unwrap().id;
        queue.mark_played(id);
        assert!(queue.is_played(id));
        assert!(!queue.is_played(queue.get(0).unwrap().id));
    }

    #[test]
    fn played_songs_are_forgotten_when_deleted() {
        let mut queue = Queue::new();
        let a = queue.add(create_test_song(0, "a"));
        queue.add(create_test_song(1, "b"));
        queue.mark_played(a);
        queue.delete_range(0, 1);
        assert!(!queue.is_played(a));
    }
}
