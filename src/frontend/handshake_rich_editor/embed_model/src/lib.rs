//! Toolkit-free state of embedded notes, albums, slideshows and videos.

pub mod album_view;
pub mod note_embed;
pub mod slideshow_view;
pub mod standalone;
pub mod video_view;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub occurrence: String,
    pub note: String,
    pub kind: String,
    pub block: String,
}

#[derive(Clone)]
pub enum Status {
    Idle,
    Loading,
    Ready { text: String, source_version: u64 },
    Missing,
    Denied,
    Failed,
}

#[derive(Default)]
pub struct PreviewStates {
    entries: std::collections::HashMap<Key, Status>,
}

impl PreviewStates {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn snapshot(&mut self, key: Key) -> Status {
        self.entries.entry(key).or_insert(Status::Idle).clone()
    }

    pub fn is_idle(&self, key: &Key) -> bool {
        matches!(self.entries.get(key), Some(Status::Idle))
    }

    pub fn insert(&mut self, key: Key, status: Status) -> Option<Status> {
        self.entries.insert(key, status)
    }

    pub fn deliver(&mut self, key: Key, status: Status, observe: impl FnOnce(&Status)) {
        if self.entries.contains_key(&key) {
            observe(&status);
            self.entries.insert(key, status);
        }
    }

    pub fn values(&self) -> impl Iterator<Item = &Status> {
        self.entries.values()
    }
}
