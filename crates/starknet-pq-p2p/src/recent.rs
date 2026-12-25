//! A bounded set that forgets its oldest entries: the pure caches of design §5.2
//! (`valid_signatures`, `invalid_signatures`, `invalid_blocks`, `known_inventory`).

use std::hash::{Hash, RandomState};

use hashlink::LinkedHashSet;

/// Keeps the `capacity` most recently inserted values.
#[derive(Debug)]
pub struct RecentSet<T> {
    /// In the order of their insertion, the oldest first.
    members: LinkedHashSet<T, RandomState>,
    capacity: usize,
}

impl<T: Eq + Hash> RecentSet<T> {
    /// A set that holds at most `capacity` values; zero means it keeps nothing.
    pub fn new(capacity: usize) -> Self {
        Self {
            members: LinkedHashSet::with_hasher(RandomState::new()),
            capacity,
        }
    }

    /// Inserts `value`, dropping the oldest value if the set is full. Returns `false` if it was
    /// already present (its age is then unchanged).
    pub fn insert(&mut self, value: T) -> bool {
        // `replace` leaves a present value at its place, where `insert` would make it the newest.
        if self.capacity == 0 || self.members.replace(value).is_some() {
            return false;
        }
        if self.members.len() > self.capacity {
            self.members.pop_front();
        }
        true
    }

    pub(crate) fn remove(&mut self, value: &T) {
        self.members.remove(value);
    }

    pub fn contains(&self, value: &T) -> bool {
        self.members.contains(value)
    }

    pub fn len(&self) -> usize {
        self.members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
}

#[cfg(test)]
#[path = "recent_test.rs"]
mod recent_test;
