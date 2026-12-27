//! Relayed blocks (design §4.5): the checks of a block as it arrives, the blocks pending their
//! transactions, and storing a block once its stateless validation ends.

use std::collections::HashSet;
use std::collections::hash_map::Entry;

use crate::block::{BlockHeader, RelayedBlock};
use crate::hash::{BlockHash, TxHash};
use crate::merkle::tx_list_root;
use crate::message::Message;
use crate::pending::{BlockOrigin, PendingBlock};
use crate::rules::ConsensusRules;
use crate::storage::{BlockStatus, BlockTx, Storage, StoredHeader, WriteOp};
use crate::transaction::TxBody;
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};

use crate::node::{BlockOutcome, BlockRuleFailure, DisconnectReason, HeaderRefusal, Node, Relay};

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    pub(super) fn on_block(
        &mut self,
        peer: PeerId,
        block: RelayedBlock,
        origin: BlockOrigin,
        now: u64,
    ) -> BlockOutcome {
        let block_hash = block.hash();
        let header = block.header;

        // Step 1: known.
        if self.chain.contains(block_hash) || self.invalid_blocks.contains(&block_hash) {
            return BlockOutcome::Known;
        }
        if self.pending.contains(block_hash) {
            self.fetch_missing_from(peer, block_hash, now);
            return BlockOutcome::Known;
        }

        // Step 2: unknown parent. A parent that failed stateless validation was never
        // stored: its child is invalid too, with no penalty.
        let Some(parent) = self.block_view(header.parent_hash) else {
            if self.invalid_blocks.contains(&header.parent_hash) {
                self.mark_invalid(block_hash);
                return BlockOutcome::Rejected;
            }
            return self.unknown_parent(peer, origin, now);
        };
        let height = parent.height + 1;

        // Step 3: a parent marked invalid makes the block invalid too; no penalty.
        if parent.status == BlockStatus::StateInvalid {
            self.mark_invalid(block_hash);
            return BlockOutcome::Rejected;
        }
        // A violation in the header or in its list disconnects the peer. The header comes first:
        // its upgrade says which rules the list follows.
        let header_check = self.check_header(&header, &block.aux_pow, &parent, &|hash| {
            self.block_view(hash)
        });
        match header_check {
            Ok(()) => {}
            Err(HeaderRefusal::Violation(reason)) => {
                self.disconnect(peer, reason, now);
                return BlockOutcome::Rejected;
            }
            // The block hangs from headers this node does not hold, as one with an unknown
            // parent does.
            Err(HeaderRefusal::UnknownAncestor) => {
                return self.unknown_parent(peer, origin, now);
            }
        }
        if block.tx_list.len() > self.config.max_txs_per_block {
            self.disconnect(
                peer,
                DisconnectReason::TooManyTxs {
                    count: block.tx_list.len(),
                },
                now,
            );
            return BlockOutcome::Rejected;
        }
        // The list itself is read only now: hashing it and looking for a repeated hash grow with
        // the block, and until here the header could have cost its sender nothing.
        if tx_list_root(&block.tx_list) != header.tx_list_commitment {
            self.disconnect(peer, DisconnectReason::CommitmentMismatch, now);
            return BlockOutcome::Rejected;
        }
        let mut listed: HashSet<TxHash> = HashSet::new();
        if !block
            .tx_list
            .iter()
            .all(|entry| listed.insert(entry.tx_hash))
        {
            self.disconnect(peer, DisconnectReason::DuplicateTxHash, now);
            return BlockOutcome::Rejected;
        }
        // After every check a failure of which is the peer's fault: a block ahead of the clock
        // is not excused from them.
        if self.config.is_too_new(header.timestamp, now) {
            return BlockOutcome::TooNew;
        }
        let (pending_cap, cap_outcome) = match origin {
            BlockOrigin::Announce => (
                self.config.max_pending_blocks_per_peer,
                BlockOutcome::Rejected,
            ),
            BlockOrigin::Sync => (
                self.config.max_pending_headers_per_peer,
                BlockOutcome::PendingCapReached,
            ),
        };
        if self.pending.count_from(peer) >= pending_cap {
            return cap_outcome;
        }

        let missing = match self.check_held_and_find_missing(&header, &block.tx_list) {
            Ok(missing) => missing,
            Err(failure) => {
                debug_assert_ne!(failure, BlockRuleFailure::MissingTx);
                self.mark_invalid(block_hash);
                return BlockOutcome::Rejected;
            }
        };

        // Step 6: forward to pool peers if first at its height. A block the chain already has
        // at this height came before this one, whatever the map says: the map is empty after
        // a restart and has no entry for a block that came by header sync.
        let mut forwarded = false;
        if origin == BlockOrigin::Announce {
            if self.chain.main_chain_at(height).is_none()
                && let Entry::Vacant(first_seen) = self.first_seen_at_height.entry(height)
            {
                first_seen.insert(block_hash);
                forwarded = true;
            }
            if forwarded {
                self.announced.insert(block_hash);
                for other in self.pool_peers(Some(peer), block_hash.0) {
                    self.send(other, Message::BlockAnnounce(block.clone()));
                }
            }
            self.relay.insert(
                block_hash,
                if forwarded {
                    Relay::ForwardedToPoolPeers
                } else {
                    Relay::NotForwarded
                },
            );
        }

        // Step 7: pending.
        let total_work = parent.total_work.plus(header.difficulty_target.work());
        let parent_pending = self.pending.contains(header.parent_hash);
        self.pending.insert(
            block_hash,
            PendingBlock {
                header,
                aux_pow: block.aux_pow,
                tx_list: block.tx_list,
                height,
                total_work,
                missing: missing.iter().copied().collect(),
                announcers: vec![peer],
                first_received: now,
                txs_asked_at: now,
                origin,
                forwarded,
            },
            parent_pending,
        );
        if origin == BlockOrigin::Announce && !missing.is_empty() {
            // Just found missing: nothing to look up again.
            self.request_txs_not_held(peer, missing.clone(), now);
        }
        if origin == BlockOrigin::Sync
            && let Some(state) = self.peers.get_mut(&peer)
        {
            state.best_header_work = state.best_header_work.max(total_work);
            state.sync_queue.push_back(block_hash);
        }
        if missing.is_empty() && !parent_pending {
            self.try_validate(block_hash, now, &mut Vec::new());
        }
        BlockOutcome::Accepted
    }

    /// Step 9: stateless validation completes once nothing is missing; then E3, releasing
    /// the children parent first, and fork choice with state validation (step 10). Writes
    /// `restorations` before validating a block that is ready.
    pub(super) fn try_validate(
        &mut self,
        block_hash: BlockHash,
        now: u64,
        restorations: &mut Vec<WriteOp>,
    ) {
        // A stack in place of recursion: a chain of pending blocks behind `block_hash` is as
        // long as the pending caps of every peer allow, which is deeper than a thread's stack.
        let mut released = vec![block_hash];
        while let Some(block_hash) = released.pop() {
            if self.store_if_complete(block_hash, now, restorations) {
                // Reversed, so the children are taken in the order `take_children` gives.
                released.extend(self.pending.take_children(block_hash).into_iter().rev());
            }
        }
    }

    /// [`Self::try_validate`] for one block, without its children. `true` if the block was
    /// stored, which releases them.
    fn store_if_complete(
        &mut self,
        block_hash: BlockHash,
        now: u64,
        restorations: &mut Vec<WriteOp>,
    ) -> bool {
        let Some(pending) = self.pending.get(block_hash) else {
            return false;
        };
        if !pending.missing.is_empty() {
            return false;
        }
        let Some(parent) = self.chain.get(pending.header.parent_hash) else {
            return false;
        };
        let header = pending.header;
        let height = pending.height;
        let tx_list = pending.tx_list.clone();
        let parent_status = parent.status;
        // Storing the block can switch chains and read back previously restored copies.
        self.flush_restorations(restorations);
        if parent_status == BlockStatus::StateInvalid
            || self.check_block_rules(&header, &tx_list).is_err()
        {
            self.drop_pending_subtree(block_hash, true, now);
            return false;
        }

        let transactions = self.take_block_transactions(tx_list);
        let removed = self.pending.remove(block_hash).expect("present");
        let stored = StoredHeader {
            header,
            height,
            total_work: removed.total_work,
            status: BlockStatus::Stored,
        };
        self.storage.write(vec![WriteOp::PutBlock {
            block_hash,
            stored,
            aux_pow: Some(removed.aux_pow),
            transactions,
        }]);
        self.chain.insert(block_hash, stored);

        self.activate_best_chain(Some(block_hash), now);
        self.pending_resolved(block_hash, now);
        true
    }

    /// Take the pending holds before removing the block. Once the write commits,
    /// every sibling can read its listed copy from storage (§5.3 E3).
    pub(super) fn take_block_transactions(&mut self, tx_list: Vec<TxListEntry>) -> Vec<BlockTx> {
        tx_list
            .into_iter()
            .map(|entry| {
                let copy = self.pending.unhold(&entry).or_else(|| {
                    self.pool
                        .listed_copy(&entry)
                        .or_else(|| self.producer.as_ref()?.candidate_txs.get(&entry))
                        .cloned()
                });
                match copy {
                    Some(transaction) => BlockTx::Signed {
                        tx_hash: entry.tx_hash,
                        transaction,
                    },
                    None => BlockTx::Stored(entry),
                }
            })
            .collect()
    }

    /// Announces the head once if it was never announced: for a head reached by sync, once the
    /// node is caught up (design §3.6).
    pub(super) fn announce_head_once(&mut self) {
        let head = self.chain.head();
        if head.height == Height::GENESIS || self.announced.contains(&head.hash) {
            return;
        }
        self.announced.insert(head.hash);
        let block = self.relayed(head.hash);
        for peer in self.handshaken_peers(Some(head.hash.0)) {
            self.send(peer, Message::BlockAnnounce(block.clone()));
        }
    }

    /// A stored block other than genesis as relayed.
    pub(super) fn relayed(&self, block_hash: BlockHash) -> RelayedBlock {
        RelayedBlock {
            header: self.chain.get(block_hash).expect("a stored block").header,
            aux_pow: Box::new(
                self.storage
                    .aux_pow(block_hash)
                    .expect("every stored block but genesis has an AuxPoW"),
            ),
            tx_list: self
                .storage
                .block_txs(block_hash)
                .expect("every stored block has its list"),
        }
    }

    fn check_block_body(&self, body: &TxBody) -> Result<(), BlockRuleFailure> {
        self.check_includable(body)
            .map_err(|_| BlockRuleFailure::InvalidBody)
    }

    /// Checks the bodies and the declared gas against the block limit (§4.5 step 9).
    /// State validation checks the exact gas total (§4.1).
    fn check_block_rules(
        &self,
        header: &BlockHeader,
        tx_list: &[TxListEntry],
    ) -> Result<(), BlockRuleFailure> {
        if header.gas_used > self.config.block_gas_limit {
            return Err(BlockRuleFailure::GasAboveLimit);
        }
        for entry in tx_list {
            let Some(body) = self.held_body(entry.tx_hash) else {
                return Err(BlockRuleFailure::MissingTx);
            };
            self.check_block_body(&body)?;
        }
        Ok(())
    }

    /// Checks available bodies and returns missing hashes in block order. Each copy
    /// must match the signer keys its block entry names (design §4.5 steps 4 and 5).
    fn check_held_and_find_missing(
        &self,
        header: &BlockHeader,
        tx_list: &[TxListEntry],
    ) -> Result<Vec<TxHash>, BlockRuleFailure> {
        if header.gas_used > self.config.block_gas_limit {
            return Err(BlockRuleFailure::GasAboveLimit);
        }
        let mut unheld_entries = Vec::new();
        for entry in tx_list {
            if let Some(held_copy) = self.in_memory_copy(entry) {
                self.check_block_body(&held_copy.body)?;
            } else {
                unheld_entries.push(entry);
            }
        }
        let rows = self.storage.listed_bodies(&unheld_entries);
        let mut missing_hashes = Vec::new();
        for (entry, row) in unheld_entries.into_iter().zip(rows) {
            if let Some(body) = row {
                self.check_block_body(&body)?;
            } else {
                missing_hashes.push(entry.tx_hash);
            }
        }
        Ok(missing_hashes)
    }

    /// Design §4.5 step 2: a block that hangs from headers this node does not hold. An
    /// announced one starts a header sync with `peer`, or, while an interval syncs, marks
    /// `peer` to be synced from when that sync ends; one of a sync ends that sync, which its
    /// caller does.
    fn unknown_parent(&mut self, peer: PeerId, origin: BlockOrigin, now: u64) -> BlockOutcome {
        if origin == BlockOrigin::Announce {
            if self.interval_sync.is_some() {
                // A sync started now would move the head, where the interval starts, and the
                // interval would be discarded once fetched (design §8.5).
                if let Some(state) = self.peers.get_mut(&peer) {
                    state.announced_during_interval = true;
                }
            } else {
                self.request_headers(peer, now);
            }
        }
        BlockOutcome::UnknownParent
    }

    /// Records that `block_hash` failed stateless validation (design §4.5 steps 4 and 9).
    fn mark_invalid(&mut self, block_hash: BlockHash) {
        self.relay.remove(&block_hash);
        if self.invalid_blocks.insert(block_hash) {
            self.metrics.invalid_blocks += 1;
        }
    }

    /// Removes a pending block and its pending descendants, marking them invalid if
    /// `invalid`; otherwise they are merely forgotten (design §4.5 step 8).
    pub(super) fn drop_pending_subtree(&mut self, block_hash: BlockHash, invalid: bool, now: u64) {
        let mut removed_hashes = Vec::new();
        for hash in self.pending.with_descendants(block_hash) {
            if self.pending.remove(hash).is_some() {
                if invalid {
                    self.mark_invalid(hash);
                } else {
                    self.relay.remove(&hash);
                }
                removed_hashes.push(hash);
            }
        }
        // Free sync slots only after removing the whole subtree, so no slot goes to a descendant.
        for hash in removed_hashes {
            self.pending_resolved(hash, now);
        }
    }

    /// Forgets pending blocks with held transactions, deepest then oldest first, until
    /// the remaining copies fit the byte limit (design §4.5 step 8).
    pub(super) fn forget_past_held_cap(&mut self, now: u64) {
        // Ending sync can move a failed pool transaction into a block already scanned.
        while self.pending.held_bytes() > self.config.max_held_bytes {
            let mut forgot_any = false;
            for block_hash in self.pending.forget_order() {
                if self.pending.held_bytes() <= self.config.max_held_bytes {
                    return;
                }
                if self.pending.lists_held(block_hash) {
                    self.drop_pending_subtree(block_hash, false, now);
                    forgot_any = true;
                }
            }
            if !forgot_any {
                return;
            }
        }
    }

    /// A pending block was stored or dropped: unblock the sync windows that held it.
    fn pending_resolved(&mut self, block_hash: BlockHash, now: u64) {
        let peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.sync_in_flight.contains(&block_hash))
            .map(|(id, _)| *id)
            .collect();
        for peer in peers {
            if let Some(state) = self.peers.get_mut(&peer) {
                state.sync_in_flight.remove(&block_hash);
            }
            self.schedule_sync(peer, now);
        }
    }
}
