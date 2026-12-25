//! Header sync (design §3.2): asking for and serving headers and the transaction lists of
//! blocks, checking headers, and scheduling which peer a node syncs from.

use std::collections::HashMap;

use crate::block::{BlockHeader, HeaderWithAuxPow, RelayedBlock};
use crate::hash::{BlockHash, TxHash};
use crate::message::{
    BlockTxHashes, BlockTxHashesReply, GetHeaders, MAX_BLOCKS_PER_TX_HASHES_REQUEST, Message,
};
use crate::pending::BlockOrigin;
use crate::rules::ConsensusRules;
use crate::storage::{BlockStatus, Storage, StoredHeader};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow};

use crate::node::{BlockOutcome, DisconnectReason, HeaderRefusal, Node, check_timestamp};

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    pub(super) fn request_headers(&mut self, peer: PeerId, now: u64) {
        // The peer an interval is being synced from is asked for that interval's headers
        // alone: a second request would be answered on the same connection, and its page
        // taken for the interval's.
        if self
            .interval_sync
            .as_ref()
            .is_some_and(|sync| sync.peer == peer)
        {
            return;
        }
        let deadline = self.config.sync_reply_deadline(now);
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        if state.headers_in_flight {
            return;
        }
        state.headers_in_flight = true;
        state.headers_deadline = deadline;
        state.headers_synced = false;
        let locator = self.chain.locator();
        self.send(
            peer,
            Message::GetHeaders(GetHeaders {
                locator,
                stop_hash: None,
            }),
        );
        // A sync that begins before the node has caught up pauses production (design §3.7).
        if self.template().is_some() && !self.may_produce() {
            self.rebuild_template(now);
        }
    }

    /// Design §3.3.
    pub(super) fn on_get_headers(&mut self, peer: PeerId, request: &GetHeaders, now: u64) {
        let Some(fork_point) = self.chain.fork_point(&request.locator) else {
            self.disconnect(peer, DisconnectReason::UnknownLocator, now);
            return;
        };
        // The blocks after a fork point: genesis, which has no AuxPoW, is never among them.
        let headers: Vec<HeaderWithAuxPow> = self
            .chain
            .main_chain_after(
                fork_point,
                request.stop_hash,
                self.config.max_headers_per_reply,
            )
            .into_iter()
            .map(|hash| HeaderWithAuxPow {
                header: self.chain.get(hash).expect("on main chain").header,
                aux_pow: self
                    .storage
                    .aux_pow(hash)
                    .expect("every stored block but genesis has an AuxPoW"),
            })
            .collect();
        self.send(peer, Message::Headers(headers));
    }

    /// Design §2.4: the transaction list of every requested block the node stores or holds as
    /// pending.
    pub(super) fn on_get_block_tx_hashes(&mut self, peer: PeerId, block_hashes: &[BlockHash]) {
        let mut reply = BlockTxHashesReply::default();
        for block_hash in block_hashes {
            let tx_list = self.storage.block_txs(*block_hash).or_else(|| {
                self.pending
                    .get(*block_hash)
                    .map(|pending| pending.tx_list.clone())
            });
            match tx_list {
                Some(tx_list) => reply.blocks.push(BlockTxHashes {
                    block_hash: *block_hash,
                    tx_list,
                }),
                None => reply.not_found.push(*block_hash),
            }
        }
        self.send(peer, Message::BlockTxHashes(reply));
    }

    /// Applies the same upgrade, target, proof of work, height and timestamp rules to relayed
    /// blocks and synced headers. The upgrade comes first, since the other checks follow its
    /// rules, and goes by the parent's height, since the header's own is checked later. A
    /// failed AuxPoW does not invalidate the block.
    /// Returns [`HeaderRefusal::UnknownAncestor`] only if the other checks pass.
    pub(super) fn check_header(
        &self,
        header: &BlockHeader,
        aux_pow: &AuxPow,
        parent: &StoredHeader,
        ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Result<(), HeaderRefusal> {
        // A header's height is its parent's plus one (design §6.1), so the height a header
        // states is its place in the chain.
        let wrong_height = HeaderRefusal::Violation(DisconnectReason::WrongHeight);
        let child_height = parent.height.0.checked_add(1).map(Height);
        let height = child_height.ok_or(wrong_height)?;
        if header.upgrade_id != self.config.upgrades.at(height).id {
            return Err(HeaderRefusal::Violation(DisconnectReason::WrongUpgradeId {
                theirs: header.upgrade_id,
            }));
        }
        let target_check = self.check_target(header, parent, ancestor);
        if let Err(HeaderRefusal::Violation(_)) = target_check {
            return target_check;
        }
        if aux_pow
            .check(&header.hash(), AUX_POW_CHAIN_ID, header.difficulty_target)
            .is_err()
        {
            return Err(HeaderRefusal::Violation(
                DisconnectReason::InvalidProofOfWork,
            ));
        }
        if header.height != height {
            return Err(wrong_height);
        }
        check_timestamp(header, parent)?;
        target_check
    }

    fn check_target(
        &self,
        header: &BlockHeader,
        parent: &StoredHeader,
        ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Result<(), HeaderRefusal> {
        let Some(target) = self.rules.next_target(parent, ancestor) else {
            return Err(HeaderRefusal::UnknownAncestor);
        };
        if header.difficulty_target != target {
            return Err(HeaderRefusal::Violation(DisconnectReason::WrongTarget));
        }
        Ok(())
    }

    /// Headers a peer's sync holds: queued, awaiting their transaction lists, or pending blocks.
    fn sync_backlog(&self, peer: PeerId) -> usize {
        let queued = self.peers.get(&peer).map_or(0, |state| {
            state.header_queue.len() + state.tx_hashes_in_flight.len()
        });
        queued + self.pending.count_from(peer)
    }

    /// Design §3.5 steps 1–3: the headers must chain from a block we know, and each must
    /// pass [`Self::check_header`]. They are queued until their transaction lists are fetched
    /// (step 4). A header stamped too far ahead of the clock ends the listing there, with no
    /// penalty (design §6.3).
    pub(super) fn on_headers(&mut self, peer: PeerId, headers: Vec<HeaderWithAuxPow>, now: u64) {
        if self.on_interval_headers(peer, &headers, now) {
            return;
        }
        // The peer's headers not yet turned into blocks, for the first link and for the
        // ancestor lookups of the difficulty rule; and whether the page was asked for before
        // the sync ended, so that, continuing from where it was, it may not link.
        let (mut views, excused): (HashMap<BlockHash, StoredHeader>, bool) = {
            let state = self.peers.get_mut(&peer).expect("checked by caller");
            if !state.headers_in_flight {
                return;
            }
            state.headers_in_flight = false;
            let views = state
                .header_queue
                .iter()
                .chain(&state.tx_hashes_in_flight)
                .chain(&state.last_header)
                .map(|stored| (stored.header.hash(), *stored))
                .collect();
            (views, std::mem::take(&mut state.excuse_unlinked_headers))
        };
        let full = headers.len() >= self.config.max_headers_per_reply;
        let cap = self.config.max_pending_headers_per_peer;
        let mut previous: Option<StoredHeader> = None;
        let mut last_received: Option<StoredHeader> = None;
        let mut cap_reached = false;
        let mut too_new = false;
        // Pending blocks of this listing that went back to the head of the peer's sync queue.
        let mut num_asked_again = 0;
        for HeaderWithAuxPow { header, aux_pow } in headers {
            let parent = match previous {
                Some(previous) => {
                    (header.parent_hash == previous.header.hash()).then_some(previous)
                }
                None => views
                    .get(&header.parent_hash)
                    .copied()
                    .or_else(|| self.block_view(header.parent_hash)),
            };
            let Some(parent) = parent else {
                if excused && previous.is_none() {
                    // No fault of the peer's: the page is dropped, and with it nothing of the
                    // ended sync is left.
                    self.schedule_sync(peer, now);
                } else {
                    self.disconnect(peer, DisconnectReason::HeadersNotLinked, now);
                }
                return;
            };
            let header_check = self.check_header(&header, &aux_pow, &parent, &|hash| {
                views.get(&hash).copied().or_else(|| self.block_view(hash))
            });
            match header_check {
                Ok(()) => {}
                Err(HeaderRefusal::Violation(reason)) => {
                    self.disconnect(peer, reason, now);
                    return;
                }
                Err(HeaderRefusal::UnknownAncestor) => {
                    // The header's parent is known; an ancestor the difficulty rule reads is
                    // not: a pending block this node forgot since, by age or past the
                    // held-bytes cap (§4.5 step 8). No fault of the peer's. As when a queued
                    // header's parent is gone, the sync ends here; the peer's next
                    // announcement of a heavier chain starts another.
                    self.abandon_header_queue(peer);
                    self.schedule_sync(peer, now);
                    return;
                }
            }
            if self.config.is_too_new(header.timestamp, now) {
                // Its descendants are stamped later still.
                too_new = true;
                break;
            }
            let block_hash = header.hash();
            let view = StoredHeader {
                header,
                height: parent.height + 1,
                total_work: parent.total_work.plus(header.difficulty_target.work()),
                status: BlockStatus::Stored,
            };
            views.insert(block_hash, view);
            previous = Some(view);
            self.known(peer, block_hash.0);
            // A pending block is not queued again for its transaction list, and the peer is a
            // source of what it lacks.
            self.sync_pending_from(peer, block_hash, &mut num_asked_again);
            let known = self.chain.contains(block_hash)
                || self.pending.contains(block_hash)
                || self.invalid_blocks.contains(&block_hash);
            if !known && self.sync_backlog(peer) >= cap {
                cap_reached = true;
                break;
            }
            let state = self.peers.get_mut(&peer).expect("still connected");
            state.best_header_work = state.best_header_work.max(view.total_work);
            if !known {
                state.header_queue.push_back(view);
                state.queued_aux_pows.insert(block_hash, aux_pow);
            }
            last_received = Some(view);
        }
        let state = self.peers.get_mut(&peer).expect("still connected");
        if last_received.is_some() {
            state.last_header = last_received;
        }
        if cap_reached {
            // The rest is asked for again from the last accepted header once the backlog
            // drains (`schedule_sync`); the peer is not synced yet.
            state.headers_paused = true;
        } else if too_new {
            // No further page is asked for, and the work the peer claimed is not held against
            // it: the claim counts headers this node does not accept yet. They are listed
            // again when the peer next announces a block this node cannot link. The peer is
            // not `headers_synced`: it holds headers past the ones taken here.
        } else if full && let Some(last) = last_received {
            if self.sync_backlog(peer) < cap {
                let locator = self.chain.locator_from(last.header.hash());
                let deadline = self.config.sync_reply_deadline(now);
                let state = self.peers.get_mut(&peer).expect("still connected");
                state.headers_in_flight = true;
                state.headers_deadline = deadline;
                self.send(
                    peer,
                    Message::GetHeaders(GetHeaders {
                        locator,
                        stop_hash: None,
                    }),
                );
            } else {
                self.peers
                    .get_mut(&peer)
                    .expect("still connected")
                    .headers_paused = true;
            }
        } else {
            // The peer's head is reached: its header chain must hold the work it claimed
            // (design §3.8).
            state.headers_synced = true;
            let best = state.best_header_work.max(self.chain.head().total_work);
            if state.claimed_work > best {
                let claimed = state.claimed_work;
                self.disconnect(
                    peer,
                    DisconnectReason::WorkClaimUnmet { claimed, best },
                    now,
                );
                return;
            }
        }
        self.schedule_sync(peer, now);
    }

    /// Design §3.5 step 4, first half: the transaction lists of synced headers. Each block
    /// is then handled like an announced one, in chain order.
    pub(super) fn on_block_tx_hashes(&mut self, peer: PeerId, reply: BlockTxHashesReply, now: u64) {
        if self.on_interval_block_tx_hashes(peer, &reply, now) {
            return;
        }
        let mut expected = {
            let state = self.peers.get_mut(&peer).expect("checked by caller");
            std::mem::take(&mut state.tx_hashes_in_flight)
        };
        if expected.is_empty() {
            return;
        }
        let mut lists: HashMap<BlockHash, Vec<TxListEntry>> = reply
            .blocks
            .into_iter()
            .map(|block| (block.block_hash, block.tx_list))
            .collect();
        while let Some(queued) = expected.pop_front() {
            let header = queued.header;
            let block_hash = header.hash();
            let Some(tx_list) = lists.remove(&block_hash) else {
                // The peer no longer holds the block: its chain changed. Start over from our
                // locator.
                self.abandon_header_queue(peer);
                self.request_headers(peer, now);
                break;
            };
            let queued_aux_pow = self
                .peers
                .get(&peer)
                .and_then(|state| state.queued_aux_pows.get(&block_hash).cloned());
            let Some(aux_pow) = queued_aux_pow else {
                // The header was queued twice and its first copy already became a block.
                continue;
            };
            let outcome = self.on_block(
                peer,
                RelayedBlock {
                    header,
                    aux_pow: Box::new(aux_pow),
                    tx_list,
                },
                BlockOrigin::Sync,
                now,
            );
            if !matches!(outcome, BlockOutcome::PendingCapReached)
                && let Some(state) = self.peers.get_mut(&peer)
            {
                state.queued_aux_pows.remove(&block_hash);
            }
            match outcome {
                BlockOutcome::Known | BlockOutcome::Accepted => {}
                BlockOutcome::Rejected | BlockOutcome::TooNew => {
                    // Its descendants cannot be accepted either.
                    self.abandon_header_queue(peer);
                    break;
                }
                BlockOutcome::PendingCapReached => {
                    if let Some(state) = self.peers.get_mut(&peer) {
                        expected.push_front(queued);
                        while let Some(queued) = expected.pop_back() {
                            state.header_queue.push_front(queued);
                        }
                    }
                    break;
                }
                BlockOutcome::UnknownParent => {
                    // Its headers linked when they arrived (design §3.5 step 1), so the parent,
                    // or an ancestor the difficulty rule reads, is a pending block this node
                    // forgot since, by age or past the held-bytes cap (§4.5 step 8): no fault
                    // of the peer's. The sync ends here; the peer's
                    // next announcement of a heavier chain starts another. A page already
                    // asked for continues from the old position and may not link: if so, it
                    // is dropped when it arrives.
                    self.abandon_header_queue(peer);
                    if let Some(state) = self.peers.get_mut(&peer)
                        && state.headers_in_flight
                    {
                        state.excuse_unlinked_headers = true;
                    }
                    break;
                }
            }
            if !self.peers.contains_key(&peer) {
                return;
            }
        }
        self.schedule_sync(peer, now);
    }

    /// Forgets the headers queued from a peer's sync.
    fn abandon_header_queue(&mut self, peer: PeerId) {
        if let Some(state) = self.peers.get_mut(&peer) {
            state.abandon_header_queue();
        }
    }

    /// Drives a peer's sync: requests the transaction lists of queued headers, then transactions
    /// block by block (design §3.5 step 4), and resumes a paused header sync once the backlog
    /// drained. Every caller is a step of the peer's sync, so a peer found idle here has just
    /// finished it.
    pub(super) fn schedule_sync(&mut self, peer: PeerId, now: u64) {
        let Some(state) = self.peers.get(&peer) else {
            return;
        };
        let cap = self.config.max_pending_headers_per_peer;

        // Transaction lists, one request at a time.
        let count = state
            .header_queue
            .iter()
            .take(MAX_BLOCKS_PER_TX_HASHES_REQUEST)
            .count();
        if state.tx_hashes_in_flight.is_empty() && count > 0 && self.pending.count_from(peer) < cap
        {
            let deadline = self.config.sync_reply_deadline(now);
            let state = self.peers.get_mut(&peer).expect("checked above");
            let batch: Vec<StoredHeader> = state.header_queue.drain(..count).collect();
            let block_hashes = batch.iter().map(|queued| queued.header.hash()).collect();
            state.tx_hashes_in_flight.extend(batch);
            state.tx_hashes_deadline = deadline;
            self.send(peer, Message::GetBlockTxHashes(block_hashes));
        }

        // Transactions, block by block. One pass asks for at most `max_sync_txs_per_pass`
        // transactions, so that a window of full blocks does not fill the peer's send queue
        // either; the blocks left are asked for as those in flight are stored. The first
        // block of a pass is asked for whatever it lacks: a block is never split.
        let mut num_requested = 0;
        loop {
            let state = self.peers.get_mut(&peer).expect("checked above");
            if state.sync_in_flight.len() >= self.config.max_blocks_in_flight_per_peer {
                break;
            }
            let Some(block_hash) = state.sync_queue.pop_front() else {
                break;
            };
            let Some(pending) = self.pending.get(block_hash) else {
                continue;
            };
            let missing: Vec<TxHash> = pending.missing.iter().copied().collect();
            if missing.is_empty() {
                continue;
            }
            if num_requested > 0
                && num_requested + missing.len() > self.config.max_sync_txs_per_pass
            {
                state.sync_queue.push_front(block_hash);
                break;
            }
            state.sync_in_flight.insert(block_hash);
            num_requested += missing.len();
            self.request_txs_not_held(peer, missing, now);
        }
        if self
            .peers
            .get(&peer)
            .is_some_and(|state| state.headers_paused)
            && self.sync_backlog(peer) < cap
        {
            let deadline = self.config.sync_reply_deadline(now);
            let state = self.peers.get_mut(&peer).expect("checked above");
            state.headers_paused = false;
            let locator = state.last_header.map_or_else(
                || self.chain.locator(),
                |last| self.chain.locator_from(last.header.hash()),
            );
            state.headers_in_flight = true;
            state.headers_deadline = deadline;
            self.send(
                peer,
                Message::GetHeaders(GetHeaders {
                    locator,
                    stop_hash: None,
                }),
            );
        }

        let Some(state) = self.peers.get(&peer) else {
            return;
        };
        if !state.is_syncing() {
            if self.is_synced() {
                self.announce_head_once();
            }
            self.resume_production(now);
        }
    }
}
