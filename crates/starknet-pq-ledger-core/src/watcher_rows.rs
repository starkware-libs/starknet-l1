//! The watcher rows one decision reads: those that decide an account's policy in force, then
//! those of that policy.

use std::collections::HashMap;

use crate::{AccountPolicyState, Address, Delay, PolicyInForce, PolicyRef, WatcherState};

/// Watcher rows read at one block position, each once: for the inclusion of a transaction,
/// the release of a transfer or a read of the head.
#[derive(Debug, Default)]
pub struct WatcherRows {
    rows: HashMap<Address, WatcherState>,
}

impl WatcherRows {
    /// Resolve the policy in force at block `timestamp`, in Unix seconds, of the account whose
    /// row is `policy`. Before that, `read` reads the rows not yet read of
    /// [`AccountPolicyState::activation_watchers`]: none once no alert can move the deadline
    /// of a pending change.
    pub fn in_force<'a>(
        &mut self,
        policy: &'a AccountPolicyState,
        timestamp: u64,
        read: impl FnMut(Address) -> WatcherState,
    ) -> PolicyInForce<'a> {
        self.read_missing(policy.activation_watchers(timestamp), read);
        policy.in_force(timestamp, |watcher| self.row(watcher).history())
    }

    /// The longest current alert among the watchers of `policy`. Before that, `read` reads
    /// those of their rows not yet read.
    pub fn watcher_delay(
        &mut self,
        policy: PolicyRef<'_>,
        read: impl FnMut(Address) -> WatcherState,
    ) -> Delay {
        self.read_missing(policy.watchers(), read);
        policy.watcher_delay(|watcher| self.row(watcher).current())
    }

    /// Read with `read` the row of each of `watchers` that is not read yet, in their order.
    pub fn read_missing(
        &mut self,
        watchers: &[Address],
        mut read: impl FnMut(Address) -> WatcherState,
    ) {
        for &watcher in watchers {
            self.rows.entry(watcher).or_insert_with(|| read(watcher));
        }
    }

    /// How many of the watchers of `policy` have no row read yet. A policy names each of its
    /// watchers once, so this is the number of rows [`Self::watcher_delay`] would read.
    pub(crate) fn num_missing(&self, policy: PolicyRef<'_>) -> usize {
        policy
            .watchers()
            .iter()
            .filter(|watcher| !self.rows.contains_key(watcher))
            .count()
    }

    /// How many rows were read.
    pub fn num_rows(&self) -> usize {
        self.rows.len()
    }

    /// The row of `watcher`.
    ///
    /// # Panics
    ///
    /// If the row was not read.
    pub fn row(&self, watcher: Address) -> &WatcherState {
        self.rows
            .get(&watcher)
            .expect("a watcher's row is read before it is asked for")
    }

    /// The row of `watcher`, moved out of the rows read.
    ///
    /// # Panics
    ///
    /// If the row was not read.
    pub fn into_row(mut self, watcher: Address) -> WatcherState {
        self.rows
            .remove(&watcher)
            .expect("a watcher's row is read before it is asked for")
    }
}

#[cfg(test)]
#[path = "watcher_rows_test.rs"]
mod watcher_rows_test;
