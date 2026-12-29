//! Relayed blocks (design §4.5): the checks of a block as it arrives, the blocks pending their
//! transactions, and storing a block once its stateless validation ends.

use std::collections::HashSet;

use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow};

use crate::block::{BlockHeader, HeaderWithAuxPow, RelayedBlock};
use crate::hash::{BlockHash, TxHash};
use crate::merkle::tx_list_root;
use crate::message::Message;
use crate::pending::{BlockOrigin, PendingBlock};
use crate::rules::ConsensusRules;
use crate::storage::{
    Arrival, ArrivalSource, BlockStatus, BlockTx, Storage, StoredHeader, WriteOp,
};
use crate::transaction::TxBody;
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};

use crate::node::{BlockOutcome, BlockRuleFailure, DisconnectReason, HeaderRefusal, Node};

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// A block as a peer announced it, or a synced header with its transaction list (design
    /// §4.5). The header and the list's size, commitment and hashes are checked first. The
    /// header is then stored and, if it was announced, relayed, before any of the block's
    /// transactions is fetched or validated and whatever becomes of them. Those are asked for
    /// only if the block is on the chain the node builds on, and only then does the list go
    /// with the header the node relays.
    pub(super) fn on_block(
        &mut self,
        peer: PeerId,
        mut block: RelayedBlock,
        origin: BlockOrigin,
        now: u64,
    ) -> BlockOutcome {
        let block_hash = block.hash();
        let header = block.header;

        // Step 1: known.
        let held_header = self.chain.get(block_hash).copied();
        if held_header.is_some_and(|stored| stored.status != BlockStatus::HeaderOnly) {
            return BlockOutcome::Known;
        }
        if self.pending.contains(block_hash) {
            self.fetch_missing_from(peer, block_hash, now);
            return BlockOutcome::Known;
        }

        // The proof of work of a header held was checked when the header was stored: that one
        // is kept, and the one a peer sends with the block again is neither checked nor stored.
        if held_header.is_some() && origin == BlockOrigin::Announce {
            block.aux_pow = Box::new(
                self.storage
                    .aux_pow(block_hash)
                    .expect("a header held is stored with its AuxPoW"),
            );
        }

        // Step 2: unknown parent.
        let Some(parent) = self.block_view(header.parent_hash) else {
            return self.on_unknown_parent(peer, &header, &block.aux_pow, origin, now);
        };
        // A header whose chain leaves the last final block is not taken (design §3.8): no
        // other check is made of it, and nothing is held against the peer.
        if held_header.is_none() && !self.chain.passes_header_floor(header.parent_hash) {
            return BlockOutcome::BelowHeaderFloor;
        }
        // A violation in the header or in its list disconnects the peer. The header comes first:
        // its upgrade says which rules the list follows.
        if held_header.is_none() {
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
                    return self.on_unknown_parent(peer, &header, &block.aux_pow, origin, now);
                }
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

        // Step 3: the header is stored and relayed before anything is known of the block's
        // transactions. One that descends from an invalid block is invalid too, and is
        // relayed all the same: its proof of work was paid for.
        let stored = match held_header {
            Some(stored) => stored,
            None => {
                let source = match origin {
                    BlockOrigin::Announce => ArrivalSource::Live,
                    BlockOrigin::Sync => ArrivalSource::Synced,
                };
                self.store_header(&header, &block.aux_pow, &parent, source, now)
            }
        };
        // The transactions are fetched only for a chain with at least the work of the current
        // one (design §3.5), a tie included, that the node may follow (design §4.10, §5.6), and
        // a block's only once its parent's are held or being fetched. A header of a fork with
        // less work stays a header. A synced header was queued for its list by the same rule
        // (`queue_bodies_to`).
        let has_the_work = stored.status != BlockStatus::StateInvalid
            && stored.total_work >= self.chain.head().total_work
            && self.may_follow(block_hash);
        let parent_is_fetched =
            parent.status == BlockStatus::Stored || self.pending.contains(header.parent_hash);
        if held_header.is_none() && origin == BlockOrigin::Announce {
            self.announced.insert(block_hash);
            // The list goes with the header only if the node goes on to fetch this block and
            // so keeps the list (`start_body`), which it does not for a peer at its cap of
            // pending blocks.
            let keeps_list = has_the_work
                && parent_is_fetched
                && self.pending.count_from(peer) < self.config.max_pending_blocks_per_peer;
            if keeps_list {
                for other in self.handshaken_peers(Some(block_hash.0)) {
                    self.send(other, Message::BlockAnnounce(block.clone()));
                }
            } else {
                self.relay_header(&header, &block.aux_pow);
            }
        }
        if stored.status == BlockStatus::StateInvalid {
            return BlockOutcome::Rejected;
        }

        // Step 4.
        if origin == BlockOrigin::Announce {
            if !has_the_work {
                return BlockOutcome::Accepted;
            }
            if !parent_is_fetched {
                // The fork grew to the chain's work from below it: the lists of its headers
                // are asked of the announcer, this block's among them.
                self.queue_bodies_to(peer, block_hash);
                self.advance_sync(peer, now);
                return BlockOutcome::Accepted;
            }
        }
        self.start_body(peer, block, stored, origin, now)
    }

    /// A header a peer pushed without its block's transaction list (design §4.5 step 6): it
    /// is checked, stored and relayed as the header of an announced block is. If its chain
    /// has the work of the current one, the lists of the headers on it whose blocks the node
    /// lacks are asked of `peer`, as in a sync (design §3.5 step 4). A header held already
    /// is not relayed again, and `peer` is one more source of those lists.
    pub(super) fn on_header_announce(
        &mut self,
        peer: PeerId,
        announced: HeaderWithAuxPow,
        now: u64,
    ) {
        let HeaderWithAuxPow { header, aux_pow } = announced;
        let block_hash = header.hash();
        if !self.chain.contains(block_hash) {
            let Some(parent) = self.block_view(header.parent_hash) else {
                self.on_unknown_parent(peer, &header, &aux_pow, BlockOrigin::Announce, now);
                return;
            };
            // As for an announced block: one whose chain leaves the last final block is
            // dropped (design §3.8).
            if !self.chain.passes_header_floor(header.parent_hash) {
                return;
            }
            let header_check =
                self.check_header(&header, &aux_pow, &parent, &|hash| self.block_view(hash));
            match header_check {
                Ok(()) => {}
                Err(HeaderRefusal::Violation(reason)) => {
                    self.disconnect(peer, reason, now);
                    return;
                }
                Err(HeaderRefusal::UnknownAncestor) => {
                    self.on_unknown_parent(peer, &header, &aux_pow, BlockOrigin::Announce, now);
                    return;
                }
            }
            if self.config.is_too_new(header.timestamp, now) {
                return;
            }
            self.store_header(&header, &aux_pow, &parent, ArrivalSource::Live, now);
            self.relay_header(&header, &aux_pow);
        }
        self.queue_bodies_to(peer, block_hash);
        // A peer with nothing queued has no sync to drive.
        if self
            .peers
            .get(&peer)
            .is_some_and(|state| !state.header_queue.is_empty())
        {
            self.advance_sync(peer, now);
        }
    }

    /// Pushes a header the node holds, without its block's transaction list, to every peer
    /// not known to have it, as a `HeaderAnnounce` (design §4.5 step 6).
    pub(super) fn relay_header(&mut self, header: &BlockHeader, aux_pow: &AuxPow) {
        let announced = Box::new(HeaderWithAuxPow {
            header: *header,
            aux_pow: aux_pow.clone(),
        });
        for peer in self.handshaken_peers(Some(header.hash().0)) {
            self.send(peer, Message::HeaderAnnounce(announced.clone()));
        }
    }

    /// Design §4.5 steps 4 to 7 for a block whose header is held and whose list passed the
    /// checks of [`Self::on_block`]: the block becomes pending, its missing transactions are
    /// asked for, and it is validated once none is missing.
    fn start_body(
        &mut self,
        peer: PeerId,
        block: RelayedBlock,
        stored: StoredHeader,
        origin: BlockOrigin,
        now: u64,
    ) -> BlockOutcome {
        let header = block.header;
        let block_hash = header.hash();
        let parent_pending = self.pending.contains(header.parent_hash);
        let parent_status = self
            .chain
            .get(header.parent_hash)
            .map(|parent| parent.status);
        match parent_status {
            Some(BlockStatus::Stored) => {}
            Some(BlockStatus::HeaderOnly) if parent_pending => {}
            Some(BlockStatus::StateInvalid) => return BlockOutcome::Rejected,
            // The parent's transactions are neither held nor being fetched: a pending block
            // this node forgot since, by age or past the held-bytes cap (§4.5 step 8).
            Some(BlockStatus::HeaderOnly) | None => return BlockOutcome::UnknownParent,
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

        // Step 7: pending.
        self.pending.insert(
            block_hash,
            PendingBlock {
                header,
                aux_pow: block.aux_pow,
                tx_list: block.tx_list,
                height: stored.height,
                total_work: stored.total_work,
                missing: missing.iter().copied().collect(),
                announcers: vec![peer],
                first_received: now,
                txs_asked_at: now,
                origin,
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
            state.best_header_work = state.best_header_work.max(stored.total_work);
            state.sync_queue.push_back(block_hash);
        }
        if missing.is_empty() && !parent_pending {
            self.store_complete_subtree(block_hash, now, &mut Vec::new());
        }
        BlockOutcome::Accepted
    }

    /// Stores a header that passed [`Self::check_header`] against `parent`, without its
    /// block's transactions.
    fn store_header(
        &mut self,
        header: &BlockHeader,
        aux_pow: &AuxPow,
        parent: &StoredHeader,
        source: ArrivalSource,
        now: u64,
    ) -> StoredHeader {
        let (stored, write) = self.hold_header(header, aux_pow, parent, source, now);
        self.storage.write(vec![write]);
        stored
    }

    /// [`Self::store_header`] but for the write, which the caller makes: a page of headers
    /// is written at once (`on_headers`), since each write waits for the disk.
    pub(super) fn hold_header(
        &mut self,
        header: &BlockHeader,
        aux_pow: &AuxPow,
        parent: &StoredHeader,
        source: ArrivalSource,
        now: u64,
    ) -> (StoredHeader, WriteOp) {
        let stored = StoredHeader {
            header: *header,
            height: parent.height + 1,
            total_work: parent.total_work.plus(header.difficulty_target.work()),
            status: if parent.status == BlockStatus::StateInvalid {
                BlockStatus::StateInvalid
            } else {
                BlockStatus::HeaderOnly
            },
            arrival: Arrival::after(parent.arrival, source, now),
            validated_secs: None,
        };
        let block_hash = header.hash();
        self.insert_header(block_hash, stored);
        let write = WriteOp::PutHeader {
            block_hash,
            stored,
            aux_pow: Box::new(aux_pow.clone()),
        };
        (stored, write)
    }

    /// Step 9: stateless validation completes once nothing is missing; then E3, releasing
    /// the children parent first, and fork choice with state validation (step 10). Writes
    /// `restorations` before validating a block that is ready.
    pub(super) fn store_complete_subtree(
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

    /// [`Self::store_complete_subtree`] for one block, without its children. `true` if the block
    /// was stored, which releases them.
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
        // A parent held as a header alone: its block is stored first.
        let Some(parent) = self
            .chain
            .get(pending.header.parent_hash)
            .filter(|parent| parent.status != BlockStatus::HeaderOnly)
        else {
            return false;
        };
        let header = pending.header;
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
        let held = *self
            .chain
            .get(block_hash)
            .expect("the header of a pending block is stored before its transactions are fetched");
        let stored = StoredHeader {
            status: BlockStatus::Stored,
            validated_secs: Some(held.arrival.validated_secs(now)),
            ..held
        };
        self.storage.write(vec![WriteOp::PutBlock {
            block_hash,
            stored,
            aux_pow: Some(removed.aux_pow),
            transactions,
        }]);
        self.insert_header(block_hash, stored);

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
        self.announce_stored_block(head.hash);
    }

    /// Announces a stored block to every peer not known to have it.
    pub(super) fn announce_stored_block(&mut self, block_hash: BlockHash) {
        self.announced.insert(block_hash);
        let block = self.relayed(block_hash);
        for peer in self.handshaken_peers(Some(block_hash.0)) {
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
    /// announced one is checked for the proof of work of the target it carries itself, since
    /// the target it must carry is unknown without its parent. That target may be the easiest,
    /// so the check alone costs the peer nothing: a listing that ends at the peer's head
    /// without the block costs it a point (`on_headers`). It then starts a header sync with `peer`, or, while
    /// an interval syncs, marks `peer` to be synced from when that sync ends. It is relayed
    /// once its parent is held, by the sync that stores it (`on_headers`). One of a sync ends
    /// that sync, which its caller does.
    fn on_unknown_parent(
        &mut self,
        peer: PeerId,
        header: &BlockHeader,
        aux_pow: &AuxPow,
        origin: BlockOrigin,
        now: u64,
    ) -> BlockOutcome {
        if origin != BlockOrigin::Announce {
            return BlockOutcome::UnknownParent;
        }
        if aux_pow
            .check(&header.hash(), AUX_POW_CHAIN_ID, header.difficulty_target)
            .is_err()
        {
            self.disconnect(peer, DisconnectReason::InvalidProofOfWork, now);
            return BlockOutcome::Rejected;
        }
        if self.interval_sync.is_some() {
            // A sync started now would move the head, where the interval starts, and the
            // interval would be discarded once fetched (design §8.5).
            if let Some(state) = self.peers.get_mut(&peer) {
                state.announced_during_interval = true;
            }
        } else {
            self.request_headers(peer, Some(header.hash()), now);
        }
        BlockOutcome::UnknownParent
    }

    /// Records that `block_hash` failed stateless validation (design §4.5 steps 4 and 9). Its
    /// header stays, marked invalid with the headers and blocks that descend from it.
    fn mark_invalid(&mut self, block_hash: BlockHash) {
        if !self.mark_invalid_with_descendants(block_hash).is_empty() {
            self.metrics.invalid_blocks += 1;
        }
    }

    /// Marks a block or header that is not on the current chain invalid, with everything held
    /// that descends from it. Returns those newly marked, `block_hash` first.
    pub(super) fn mark_invalid_with_descendants(
        &mut self,
        block_hash: BlockHash,
    ) -> Vec<BlockHash> {
        let marked = self.chain.mark_invalid(block_hash);
        self.storage.write(
            marked
                .iter()
                .map(|hash| WriteOp::SetBlockStatus {
                    block_hash: *hash,
                    status: BlockStatus::StateInvalid,
                })
                .collect(),
        );
        marked
    }

    /// Removes a pending block and its pending descendants, marking them invalid if
    /// `invalid`; otherwise they are merely forgotten (design §4.5 step 8).
    pub(super) fn drop_pending_subtree(&mut self, block_hash: BlockHash, invalid: bool, now: u64) {
        let mut removed_hashes = Vec::new();
        for hash in self.pending.with_descendants(block_hash) {
            if self.pending.remove(hash).is_some() {
                if invalid {
                    self.mark_invalid(hash);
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
            self.advance_sync(peer, now);
        }
    }
}
