//! The state a block executes against (design §4.2): the head's state, with the rows the block
//! has written so far on top.
//!
//! The executor reads and writes the state tables through [`BlockState`] while it applies a
//! block, or checks one transaction against the head. Nothing reaches the storage from here:
//! [`BlockState::into_rows`] gives the rows to write and the undo record's rows, and a state
//! that is dropped leaves the head's state as it was.

use core::hash::Hash;
use std::collections::HashMap;

use crate::delayed_queue_in_block::{DelayedQueueError, DelayedQueueInBlock};
use crate::executor::Executor;
use crate::hash::Address;
use crate::storage::{
    AccountPolicyState, AccountRecord, DelayedTransfer, DelayedTransferKey, StateRow, StateStorage,
    WatcherState,
};

/// One state table as a block sees it while it executes: the head's rows, with the rows the
/// block has written so far on top.
#[derive(Debug)]
pub(crate) struct TableInBlock<K, V> {
    /// Every row the block read, as it was at the head: read from the head's state once, and
    /// kept for the undo record.
    at_head: HashMap<K, V>,
    /// Every row the block wrote, as it is now.
    written: HashMap<K, V>,
    /// The writes since the last [`Self::checkpoint`], oldest first: the key, and what
    /// `written` held under it before the write, `None` for a row not yet written.
    journal: Vec<(K, Option<V>)>,
}

impl<K: Copy + Eq + Hash, V: Clone> TableInBlock<K, V> {
    pub(crate) fn new() -> Self {
        Self {
            at_head: HashMap::new(),
            written: HashMap::new(),
            journal: Vec::new(),
        }
    }

    /// The row under `key` as the block sees it now. A row the block has not written is the
    /// head's, which `read_at_head` gives the first time the block asks for it.
    pub(crate) fn read(&mut self, key: K, read_at_head: impl FnOnce() -> V) -> V {
        self.read_ref(key, read_at_head).clone()
    }

    fn read_ref(&mut self, key: K, read_at_head: impl FnOnce() -> V) -> &V {
        if let Some(written) = self.written.get(&key) {
            return written;
        }
        self.at_head.entry(key).or_insert_with(read_at_head)
    }

    /// The row under `key` if the block has written it, as it is now; `None` for a row the
    /// block has not written, or whose writes were all rolled back.
    pub(crate) fn written(&self, key: &K) -> Option<&V> {
        self.written.get(key)
    }

    /// Writes `value` under `key`. The row's value at the head is what the undo record keeps:
    /// for a row the block has neither read nor written, `read_at_head` gives it first.
    pub(crate) fn write(&mut self, key: K, value: V, read_at_head: impl FnOnce() -> V) {
        if !self.written.contains_key(&key) {
            self.at_head.entry(key).or_insert_with(read_at_head);
        }
        let previous = self.written.insert(key, value);
        self.journal.push((key, previous));
    }

    /// Marks the point [`Self::rollback`] returns to: the writes so far stay.
    pub(crate) fn checkpoint(&mut self) {
        self.journal.clear();
    }

    /// Takes back every write since the last [`Self::checkpoint`], or since the table was
    /// made. What was read at the head is kept: it is still the head's.
    pub(crate) fn rollback(&mut self) {
        while let Some((key, previous)) = self.journal.pop() {
            match previous {
                Some(value) => self.written.insert(key, value),
                None => self.written.remove(&key),
            };
        }
    }

    /// Every row the block wrote, once however many times it wrote it: its key, its value
    /// now, and its value at the head.
    pub(crate) fn into_written(mut self) -> impl Iterator<Item = (K, V, V)> {
        self.written.into_iter().map(move |(key, value)| {
            let value_at_head = self
                .at_head
                .remove(&key)
                .expect("a write keeps the row's value at the head before the row is written");
            (key, value, value_at_head)
        })
    }
}

/// The state a block executes against: one [`TableInBlock`] per state table that is read by
/// key, and the queue of delayed transfers, which is also read in key order. Account records
/// are read through the executor's cache, the other tables from the storage.
pub(crate) struct BlockState<'a, S> {
    executor: &'a Executor,
    storage: &'a S,
    accounts: TableInBlock<Address, AccountRecord>,
    account_policy_states: TableInBlock<Address, Option<AccountPolicyState>>,
    watchers: TableInBlock<Address, WatcherState>,
    delayed_queue: DelayedQueueInBlock,
}

impl<'a, S: StateStorage> BlockState<'a, S> {
    /// The state at the head, with nothing written.
    pub(crate) fn new(executor: &'a Executor, storage: &'a S) -> Self {
        Self {
            executor,
            storage,
            accounts: TableInBlock::new(),
            account_policy_states: TableInBlock::new(),
            watchers: TableInBlock::new(),
            delayed_queue: DelayedQueueInBlock::new(),
        }
    }

    /// The record of `address` as the block sees it now: the empty record for an address
    /// with none.
    pub(crate) fn account(&mut self, address: Address) -> AccountRecord {
        let (executor, storage) = (self.executor, self.storage);
        self.accounts
            .read(address, || executor.view(storage, address))
    }

    /// Writes the record of `address`.
    pub(crate) fn set_account(&mut self, address: Address, record: AccountRecord) {
        let (executor, storage) = (self.executor, self.storage);
        self.accounts
            .write(address, record, || executor.view(storage, address));
    }

    /// Whether `address` has a record now: one that is not the empty record.
    pub(crate) fn account_exists(&mut self, address: Address) -> bool {
        self.account(address) != AccountRecord::default()
    }

    /// The policy row of the account at `address`, as the block sees it now; `None` for an
    /// account that set no policy.
    pub(crate) fn account_policy_state(&mut self, address: Address) -> Option<AccountPolicyState> {
        let storage = self.storage;
        self.account_policy_states
            .read(address, || storage.account_policy_state(address))
    }

    /// Writes the policy row of the account at `address`; `None` deletes it.
    pub(crate) fn set_account_policy_state(
        &mut self,
        address: Address,
        policy_state: Option<AccountPolicyState>,
    ) {
        let storage = self.storage;
        self.account_policy_states.write(address, policy_state, || {
            storage.account_policy_state(address)
        });
    }

    pub(crate) fn watcher(&mut self, address: Address) -> &WatcherState {
        self.watchers
            .read_ref(address, || self.storage.watcher(address))
    }

    pub(crate) fn set_watcher(&mut self, address: Address, watcher: WatcherState) {
        self.watchers
            .write(address, watcher, || self.storage.watcher(address));
    }

    /// Marks the point [`Self::rollback`] returns to, in every table: before a transaction.
    pub(crate) fn checkpoint(&mut self) {
        self.accounts.checkpoint();
        self.account_policy_states.checkpoint();
        self.watchers.checkpoint();
        self.delayed_queue.checkpoint();
    }

    /// Takes back every write since the last [`Self::checkpoint`], in every table: what a
    /// transaction that failed had written before it failed.
    pub(crate) fn rollback(&mut self) {
        self.accounts.rollback();
        self.account_policy_states.rollback();
        self.watchers.rollback();
        self.delayed_queue.rollback();
    }

    /// The rows the block wrote, in no order, and the same rows as they were at the head, in
    /// key order, as the undo record holds them: one entry per row, however many times the
    /// block wrote it. The writes are put in key order when they are committed.
    pub(crate) fn into_rows(self) -> (Vec<StateRow>, Vec<StateRow>) {
        let accounts = self
            .accounts
            .into_written()
            .map(|(address, record, record_at_head)| {
                (
                    StateRow::Account(address, record),
                    StateRow::Account(address, record_at_head),
                )
            });
        let account_policy_states = self.account_policy_states.into_written().map(
            |(address, policy_state, policy_state_at_head)| {
                (
                    StateRow::AccountPolicyState(address, policy_state),
                    StateRow::AccountPolicyState(address, policy_state_at_head),
                )
            },
        );
        let (rows, mut rows_at_head): (Vec<StateRow>, Vec<StateRow>) = accounts
            .chain(account_policy_states)
            .chain(
                self.watchers
                    .into_written()
                    .map(|(address, watcher, before)| {
                        (
                            StateRow::Watcher(address, watcher),
                            StateRow::Watcher(address, before),
                        )
                    }),
            )
            .chain(self.delayed_queue.into_written())
            .unzip();
        rows_at_head.sort_by_key(StateRow::key);
        (rows, rows_at_head)
    }
}

/// The queue of delayed transfers (`docs/agents/ACCOUNT_TX_DESIGN.md`, 2.2), as the block sees
/// it now.
impl<S: StateStorage> BlockState<'_, S> {
    /// The first row of the queue at or after `from`, with its key: the row of the least key
    /// that is not below `from`. `None` when the queue holds no row there. The head of the
    /// queue is the first row at or after the least key; a reader that walks the queue passes
    /// the successor of the key it read last ([`DelayedTransferKey::successor`]).
    pub(crate) fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        self.delayed_queue.first_at_or_after(from, self.storage)
    }

    /// Puts `delayed_transfer` in the queue, to be released at `release_time`, a timestamp in
    /// seconds, under the next sequence number, and returns its key. On an error nothing is
    /// written.
    pub(crate) fn push_delayed_transfer(
        &mut self,
        release_time: u64,
        delayed_transfer: DelayedTransfer,
    ) -> Result<DelayedTransferKey, DelayedQueueError> {
        self.delayed_queue
            .push(release_time, delayed_transfer, self.storage)
    }

    /// Deletes the row of the queue under `key`. On an error nothing is written.
    pub(crate) fn delete_delayed_transfer(
        &mut self,
        key: DelayedTransferKey,
    ) -> Result<(), DelayedQueueError> {
        self.delayed_queue.delete(key, self.storage)
    }
}

#[cfg(test)]
#[path = "block_state_test.rs"]
mod block_state_test;
