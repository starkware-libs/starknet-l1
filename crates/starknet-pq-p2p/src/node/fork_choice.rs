//! Fork choice and state validation (design §4.6, §5.3 E4 to E8): moving to the best chain,
//! connecting and disconnecting blocks, and placing again the transactions a move touched.

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use crate::executor::SignedBody;
use crate::hash::{Address, BlockHash};
use crate::node::fast_sync::count_of;
use crate::rules::ConsensusRules;
use crate::storage::{ChainHead, Storage, StoredHeader, WriteOp};
use crate::transaction::{Transaction, TxBody};
use crate::tx_list_entry::listed_tx_hashes;
use tracing::error;

use crate::node::{Action, Node, Offer, touched_address};

/// What the node logs when its finality windows halt, and at a start on a stored halt.
pub(super) const FINALITY_HALTED: &str = "finality halted: a live header came on the last decided block, or on the synced headers above it, and no valid block followed it within the delay; nothing more is pinned until a person looks into it";

/// What the node logs when it refuses a chain with more work because it pruned what following
/// it needs.
const HEAVIER_CHAIN_REFUSED: &str = "a chain with more work leaves the current one below what this node pruned, so the node cannot follow it and stays where it is; if the network is on that chain, start the node on an empty data directory";

/// What the node logs when it is asked whether it may follow a chain with more work than its
/// own that leaves the last decided block ([`Node::may_follow`]).
const HEAVIER_CHAIN_LEAVES_DECIDED: &str = "a chain with more work than this node's leaves the last block its finality windows decided: the node stays on its own chain, and a person has to look into it if the network follows the other";

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Moves the node to the stored chain with the most work that holds no invalid block,
    /// validating the state of every block it connects (design §4.6). A block that fails is
    /// marked invalid with its descendants and fork choice runs again over all stored chains;
    /// it ends because every round marks at least one block.
    ///
    /// At startup (`None`), search all stored branches in case a stop interrupted a
    /// switch. Afterwards only the newly stored block can beat the previous head.
    ///
    /// The finality windows do what is due at `now` first (design §4.10): a pin that is due
    /// is made on the chain the node is on, before a chain that leaves it can be chosen,
    /// whether or not a tick came since the pin's time.
    pub(super) fn activate_best_chain(&mut self, stored_block: Option<BlockHash>, now: u64) {
        self.advance_finality(now);
        let previous_head = self.chain.head();
        let start = previous_head.hash;
        let mut moved = false;
        let mut reorged = false;
        let mut best = match stored_block {
            None => self.best_stored_block(start),
            Some(hash) => {
                let candidate = if self.chain.beats_head(hash) {
                    hash
                } else {
                    start
                };
                // The head is the best stored block here: fork choice ends on that block, and a
                // proven interval only extends it. So a block that extends the head beats every
                // other. It skips the search, which looks at every header on top of the decided
                // floor's block and would make a debug build quadratic over a long chain.
                if self
                    .chain
                    .get(hash)
                    .is_none_or(|stored| stored.header.parent_hash != start)
                {
                    debug_assert_eq!(
                        candidate,
                        self.chain.best_block(Some(start)),
                        "only the newly stored block can beat the head"
                    );
                }
                candidate
            }
        };
        while let Some(path) = self.chain.path_to(best) {
            reorged |= !path.disconnect.is_empty();
            moved |= !path.disconnect.is_empty();
            for block_hash in path.disconnect {
                self.disconnect_block(block_hash);
            }
            let mut failed = false;
            for block_hash in path.connect {
                // A metric (`duration_counts.rs`): no decision reads it.
                let connect_started = Instant::now();
                if self.connect_block(block_hash, now) {
                    self.metrics
                        .block_connect_durations
                        .observe(connect_started.elapsed());
                    moved = true;
                } else {
                    failed = true;
                    break;
                }
            }
            if !failed {
                break;
            }
            best = if stored_block.is_some() {
                // The switch was to the branch of `stored_block`. The failed block is marked
                // invalid with its descendants, `stored_block` among them. What is left of
                // the branch was stored before and did not beat `start` then, and a tie goes
                // to `start`.
                debug_assert_eq!(
                    start,
                    self.chain.best_block(Some(start)),
                    "after a failed switch the block the node stood on is the best again"
                );
                start
            } else {
                // At startup a third branch or the valid prefix can still beat the old head.
                self.best_stored_block(start)
            };
        }
        self.head_is_best_stored_block = true;
        if stored_block.is_none() {
            // An earlier run may have stored a chain the node cannot follow: this logs it.
            self.may_follow(self.chain.heaviest_header());
        }
        if !moved && stored_block.is_some() {
            return;
        }
        let new_head = self.chain.head().hash != start;
        if reorged && new_head {
            self.metrics.reorgs += 1;
        }
        // Startup publishes the final head even without a move. It builds no template: a node
        // starts producing at its first mining call.
        self.head_changed(previous_head, new_head || stored_block.is_none(), now);
    }

    /// Lets the finality windows do what is due at `now` (design §4.10): what they decide is
    /// stored, and the node follows no chain that leaves the last block they decided.
    pub(super) fn advance_finality(&mut self, now: u64) {
        let Some(finality) = &mut self.finality else {
            return;
        };
        let was_halted = finality.state().halted_start_secs.is_some();
        if finality.advance(&self.chain, now) {
            let state = finality.state().clone();
            if !was_halted && state.halted_start_secs.is_some() {
                error!(target: "finality", decided = %state.decided, "{FINALITY_HALTED}");
            }
            self.chain.set_decided_floor(state.decided);
            // TODO(yoav): When this floor moves up, delete the headers off the
            // current chain that no longer pass it, from the chain index and from storage.
            // Until then they stay stored, and no header is taken on top of them.
            self.chain.set_header_floor(state.last_final);
            self.storage.write(vec![WriteOp::PutFinalityState(state)]);
            self.drop_fetches_off_the_floor(now);
        }
    }

    /// Whether the node may follow the chain that ends at the header `tip`
    /// ([`ChainIndex::passes_follow_floor`](crate::chain::ChainIndex::passes_follow_floor)).
    /// A chain with more work than the current one that it may not follow may be the network's,
    /// so it is logged as an error. One that leaves the last decided block (design §4.10) is
    /// logged once for each decided block: the node cannot join it. One that the finality
    /// windows would let it follow, but that leaves a block it pruned, is logged once for each
    /// branch while the node remembers it (`REFUSED_BRANCHES_REMEMBERED`): this node needs new
    /// data to join it.
    pub(super) fn may_follow(&mut self, tip: BlockHash) -> bool {
        if self.chain.passes_follow_floor(tip) {
            return true;
        }
        let has_more_work = self
            .chain
            .get(tip)
            .is_some_and(|stored| stored.total_work > self.chain.head().total_work);
        if !has_more_work {
            return false;
        }
        if !self.chain.passes_decided_floor(tip) {
            if let Some(finality) = &self.finality
                && self.heavier_chain_logged_at != Some(finality.state().decided)
            {
                let decided = finality.state().decided;
                self.heavier_chain_logged_at = Some(decided);
                error!(target: "finality", %decided, %tip, "{HEAVIER_CHAIN_LEAVES_DECIDED}");
            }
        } else if let Some(branch) = self.chain.branch_start(tip)
            && self.refused_branches.insert(branch)
        {
            let head = self.chain.head().hash;
            error!(target: "pruning", %tip, %branch, %head, "{HEAVIER_CHAIN_REFUSED}");
        }
        false
    }

    /// Stops fetching the chains the node may no longer follow, after the last decided block or
    /// the pruning pass moved: the headers queued for their lists and the lists asked for, of
    /// each peer, and the pending blocks. Their headers stay. Each entry is looked at: one
    /// peer's queue can hold headers of several chains. It walks each of them, and each pending
    /// block, down to the current chain. A chain with more work than the current one is logged
    /// as [`Self::may_follow`] does: its peer may never announce it again.
    pub(super) fn drop_fetches_off_the_floor(&mut self, now: u64) {
        let head_work = self.chain.head().total_work;
        let mut heavier_dropped: Vec<BlockHash> = Vec::new();
        for state in self.peers.values_mut() {
            let num_fetched = state.header_queue.len() + state.tx_hashes_in_flight.len();
            let passes =
                |queued: &StoredHeader| self.chain.passes_follow_floor(queued.header.hash());
            heavier_dropped.extend(
                state
                    .header_queue
                    .iter()
                    .chain(&state.tx_hashes_in_flight)
                    .chain(&state.last_header)
                    .filter(|queued| queued.total_work > head_work && !passes(queued))
                    .map(|queued| queued.header.hash()),
            );
            let first_queued = state.first_queued();
            state.header_queue.retain(passes);
            state.end_wait_if_first_queued_changed(first_queued);
            // The lists asked for stay paired with the reply, which drops those of a chain
            // off the floor (`on_block_tx_hashes`).
            let num_kept = state.header_queue.len()
                + state
                    .tx_hashes_in_flight
                    .iter()
                    .filter(|queued| passes(queued))
                    .count();
            // A reply being read holds its headers itself, so they are not counted here:
            // the listing is judged by its last header, and one that passes goes on.
            let listing_passes = state.last_header.as_ref().is_some_and(passes);
            let had_a_sync = num_fetched > 0 || state.headers_paused;
            if num_kept == 0 && had_a_sync && !listing_passes {
                // Nothing of the sync is left and its listing left the floor: the queue, the
                // lists asked for and a paused listing are dropped, also one that waited on
                // pending blocks alone, which go below. A page of headers asked
                // for is still read when it comes, and what of it passes is queued again.
                state.abandon_header_queue();
            }
        }
        let off_the_floor: Vec<BlockHash> = self
            .pending
            .iter()
            .map(|(block_hash, _)| *block_hash)
            .filter(|block_hash| !self.chain.passes_follow_floor(*block_hash))
            .collect();
        for block_hash in heavier_dropped.iter().chain(&off_the_floor) {
            self.may_follow(*block_hash);
        }
        for block_hash in off_the_floor {
            self.drop_pending_subtree(block_hash, false, now);
        }
    }

    /// Puts a header in the chain index, or the header as it is now in place of the one
    /// held, and tells the finality windows of it: every header the node comes to hold goes
    /// through here, so none opens a window late. Telling them again of one held is harmless:
    /// its arrival is the same.
    pub(super) fn insert_header(&mut self, block_hash: BlockHash, stored: StoredHeader) {
        self.chain.insert(block_hash, stored);
        if let Some(finality) = &mut self.finality {
            finality.header_stored(&self.chain, block_hash);
        }
    }

    /// The best stored block by a search of those on chains the node may follow, preferring
    /// `stood_on` among equals ([`ChainIndex::best_block`](crate::chain::ChainIndex::best_block)).
    fn best_stored_block(&mut self, stood_on: BlockHash) -> BlockHash {
        self.metrics.stored_block_scans += 1;
        self.chain.best_block(Some(stood_on))
    }

    /// E5: reverts the head block and takes it off the current chain.
    fn disconnect_block(&mut self, block_hash: BlockHash) {
        let head = self.chain.head();
        assert_eq!(head.hash, block_hash, "disconnect: not the head");
        let header = self
            .chain
            .get(block_hash)
            .expect("the head is stored")
            .header;
        let tx_list = self
            .storage
            .block_txs(block_hash)
            .expect("a stored block's transaction list is stored with it");
        // The executor reads no node storage: the undo record is read here and handed to it.
        let undo = self
            .storage
            .block_undo(block_hash)
            .expect("disconnect: a block of the current chain has an undo record");
        // The accounts the reversal changes are those of the rows it writes back.
        self.touched
            .extend(undo.rows_before.iter().filter_map(touched_address));
        // The block's entries in the status index are of its transactions and of the
        // transfers its release phase examined, which its list of releases names.
        let mut transfer_hashes = listed_tx_hashes(&tx_list);
        transfer_hashes.extend(
            self.storage
                .block_releases(block_hash)
                .expect(
                    "disconnect: a block of the current chain above genesis has its list of \
                     releases",
                )
                .iter()
                .map(|release| release.tx_hash),
        );
        let mut ops = self.executor.revert(&header, undo, &transfer_hashes);
        self.undone_since_head_change = true;
        // What the block takes with it of the proven chain (design §8.6), in the same write.
        let proven_drops = self.proven_drops_at_disconnect(head.height);
        let drops_proven_rows = !proven_drops.is_empty();
        ops.extend(proven_drops);
        self.chain.disconnect_head();
        ops.push(WriteOp::DisconnectHead {
            new_head: self.chain.head(),
        });
        self.storage.write(ops);
        if drops_proven_rows {
            self.proven_chain_cut_back();
        }
        self.metrics.blocks_disconnected += 1;
        self.metrics.txs_disconnected += count_of(tx_list.len());
        self.returning.extend(tx_list);
    }

    /// E4: applies a stored child of the head, which is its state validation, and makes it the
    /// head. Returns false if the block fails (E8): it is marked invalid with its descendants
    /// and the state is unchanged.
    fn connect_block(&mut self, block_hash: BlockHash, now: u64) -> bool {
        let stored = *self.chain.get(block_hash).expect("a stored block");
        let header = stored.header;
        let tx_list = self
            .storage
            .block_txs(block_hash)
            .expect("a stored block's transaction list is stored with it");
        // Storage guarantees each listed authorization exists. Execution takes the
        // signer keys directly from the block's list.
        let bodies: Vec<TxBody> = self
            .storage
            .tx_bodies(&listed_tx_hashes(&tx_list))
            .into_iter()
            .map(|body| body.expect("every stored block has its transaction bodies"))
            .collect();
        let signed_bodies = bodies
            .iter()
            .zip(&tx_list)
            .map(|(body, entry)| SignedBody::from_entry(body, entry))
            .collect::<Vec<_>>();
        let applied = self.executor.apply_block(
            &self.storage,
            &self.rules,
            &self.config.execution_params(header.height),
            self.config.block_gas_limit,
            &header,
            &signed_bodies,
        );
        let applied = match applied {
            Ok(applied) => applied,
            Err(failure) => {
                // The verdict is stored without its reason, which may be the node's own broken
                // state.
                error!(
                    target: "producer::chain",
                    height = %header.height,
                    %block_hash,
                    ?failure,
                    "a block failed state validation"
                );
                self.mark_state_invalid(block_hash, now);
                return false;
            }
        };
        let mut ops = applied.writes;
        // The accounts the block changes are those of the state rows it writes: its
        // senders, its recipients and the address its reward goes to.
        self.touched.extend(ops.iter().filter_map(|op| match op {
            WriteOp::PutStateRow(row) => touched_address(row),
            _ => None,
        }));
        self.chain.connect(block_hash);
        ops.push(WriteOp::ConnectHead {
            head: self.chain.head(),
        });
        self.storage.write(ops);
        for entry in &tx_list {
            self.remove_included(entry);
        }
        self.metrics.blocks_connected += 1;
        self.metrics.txs_connected += count_of(tx_list.len());
        self.metrics
            .connected_by_signature_type
            .add(&applied.signature_type_totals);
        self.metrics.count_releases(&applied.releases);
        true
    }

    /// E8: a block failed state validation. The verdict is permanent: it depends only on the
    /// block and its ancestors.
    fn mark_state_invalid(&mut self, block_hash: BlockHash, now: u64) {
        self.metrics.state_invalid_blocks += 1;
        let marked = self.mark_invalid_with_descendants(block_hash);
        for hash in marked {
            for child in self.pending.take_children(hash) {
                self.drop_pending_subtree(child, true, now);
            }
        }
    }

    /// E6: the chain moved from `previous_head`, by one block or by a whole switch. `new_head`
    /// is false when a failed switch brought the node back to the head it started from: the
    /// pool is settled all the same, but nobody is told of a head change.
    pub(super) fn head_changed(&mut self, previous_head: ChainHead, new_head: bool, now: u64) {
        let head = self.chain.head();

        // Step 1: place again the transactions of every changed account, against the new
        // state: its pool transaction and its returning
        // transactions that no block of the new chain includes; together, in nonce order.
        let mut returning: BTreeMap<Address, Vec<Transaction>> = BTreeMap::new();
        let mut seen_entries = HashSet::new();
        for entry in std::mem::take(&mut self.returning) {
            let tx_hash = entry.tx_hash;
            if !seen_entries.insert(entry.storage_key())
                || self.pool.contains(tx_hash)
                || self.is_included(tx_hash)
            {
                continue;
            }
            self.forget_who_knows(tx_hash);
            if let Some(transaction) = self.storage.stored_copy(&entry) {
                returning
                    .entry(transaction.sender())
                    .or_default()
                    .push(transaction);
            }
        }
        let mut accounts = std::mem::take(&mut self.touched);
        accounts.extend(returning.keys().copied());
        let next_upgrade = self.config.upgrades.at(head.next_height());
        if std::mem::take(&mut self.undone_since_head_change)
            || next_upgrade.height > previous_head.next_height()
        {
            // Undoing a block can remove a recipient's record, which raises the gas of a
            // transaction that pays it, and an upgrade can change the key that signs for an
            // account: every pool transaction is checked again.
            accounts.extend(self.pool.senders());
        }
        for account in accounts {
            let returned = returning.remove(&account).unwrap_or_default();
            self.place_again(account, returned, now);
        }

        // Steps 3–4: the time limits.
        self.age_out(now);

        if new_head {
            self.actions.push(Action::HeadChanged(head));
        }
        // Step 5.
        self.rebuild_template(now);
        if new_head {
            // Step 6, after the rebuild, which can drop a submission from the pool.
            for tx_hash in std::mem::take(&mut self.submitted_since_head_change) {
                self.rebroadcast_transaction(tx_hash);
            }
        }
    }

    fn place_again(&mut self, account: Address, mut returned: Vec<Transaction>, now: u64) {
        if let Some(hash) = self.pool.of_sender(account) {
            let transaction = self
                .pool
                .transaction(hash)
                .expect("sender has a pool entry");
            if self.check_state(transaction).is_err() {
                self.remove_from_pool(hash);
            }
        }

        // A valid incumbent keeps its slot unless a returning transaction beats it.
        returned.sort_by_key(|tx| {
            (
                tx.body.nonce,
                core::cmp::Reverse(tx.body.price),
                tx.tx_hash(self.config.chain_id),
            )
        });
        for transaction in returned {
            let offer = Offer {
                from: None,
                announce: false,
                seen: now,
            };
            let _ = self.place(transaction, offer);
        }
    }
}
