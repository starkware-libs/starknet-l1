//! Header sync (design §3.2): asking for and serving headers and the transaction lists of
//! blocks, checking headers, and scheduling which peer a node syncs from.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::block::{BlockHeader, HeaderWithAuxPow, RelayedBlock};
use crate::hash::{BlockHash, TxHash};
use crate::message::{
    BlockTxHashes, BlockTxHashesReply, GetHeaders, MAX_BLOCKS_PER_TX_HASHES_REQUEST, Message,
};
use crate::pending::BlockOrigin;
use crate::rules::ConsensusRules;
use crate::storage::{ArrivalSource, BlockStatus, Storage, StoredHeader};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow};
use starknet_pq_pow::work::Work;
use tracing::warn;

use crate::node::{BlockOutcome, DisconnectReason, HeaderRefusal, Node, check_timestamp};

/// The wait before a peer is asked again for a list it lacked (design §3.5 step 4), in
/// seconds: a peer that relayed a header before fetching its block is given the time to fetch
/// it, and each miss costs it a bad point, so with the scores halved each minute the peer is
/// disconnected at its fourth or fifth miss in a row. A block old enough to be pruned is no
/// such miss (`Node::may_be_pruned`).
pub(super) const TX_LIST_RETRY_WAIT_SECS: u64 = 30;

/// The warning of a node that waits for a block every peer that listed it pruned.
const NO_PEER_GIVES_BLOCK: &str =
    "no peer that listed this block kept its transactions: the node waits for one that did";

/// How the reading of one `Headers` page ended.
enum PageEnd {
    /// Every header was taken.
    Taken,
    /// At a header stamped too far ahead of the clock: it and those after it are not taken.
    TooNew,
    /// At a header that breaks a rule: the peer is disconnected.
    Fault(DisconnectReason),
    /// At a header whose target the difficulty rule cannot say from the headers held.
    UnknownAncestor,
    /// At a header whose chain leaves the last final block: this node cut the listing.
    BelowHeaderFloor,
}

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Asks `peer` for the headers after our locator. `stop_hash` names a block the peer
    /// announced whose parent we lack, which the peer may hold off its chain (design §3.3 step
    /// 3); `None` asks for its chain.
    pub(super) fn request_headers(&mut self, peer: PeerId, stop_hash: Option<BlockHash>, now: u64) {
        // The peer an interval is being synced from is asked for that interval's headers
        // alone: a second request would be answered on the same connection, and its page
        // taken for the interval's.
        if self.is_syncing_interval_from(peer) {
            return;
        }
        let deadline = self.config.sync_reply_deadline(now);
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        // One listing at a time is open to a peer. One that waits for the backlog to drain
        // is open too: `advance_sync` asks for its next page, and a request sent meanwhile
        // would be answered beside that one.
        if state.headers_in_flight || state.headers_paused {
            return;
        }
        state.headers_in_flight = true;
        state.headers_deadline = deadline;
        state.headers_synced = false;
        state.headers_stop_hash = stop_hash;
        state.headers_listed_work = Work::ZERO;
        let locator = self.chain.locator();
        self.send(peer, Message::GetHeaders(GetHeaders { locator, stop_hash }));
        // A sync that begins before the node has caught up pauses production (design §3.7).
        if self.template().is_some() && !self.may_produce() {
            self.rebuild_template(now);
        }
    }

    /// Design §3.3.
    pub(super) fn on_get_headers(&mut self, peer: PeerId, request: &GetHeaders, now: u64) {
        let max = self.config.max_headers_per_reply;
        // A side branch is served only to a request that names its end, as a peer does for a
        // block it was announced: a sync of the node's chain gets the current chain, the one
        // this node validated.
        let side_branch_end = request
            .stop_hash
            .filter(|hash| self.chain.contains(*hash) && !self.chain.is_on_main_chain(*hash));
        let block_hashes = match side_branch_end {
            Some(end) => self.chain.side_branch_after(&request.locator, end, max),
            None => self.chain.fork_point(&request.locator).map(|fork_point| {
                self.chain
                    .main_chain_after(fork_point, request.stop_hash, max)
            }),
        };
        let Some(block_hashes) = block_hashes else {
            self.disconnect(peer, DisconnectReason::UnknownLocator, now);
            return;
        };
        // The blocks after a fork point: genesis, which has no AuxPoW, is never among them.
        let headers: Vec<HeaderWithAuxPow> = block_hashes
            .into_iter()
            .map(|hash| HeaderWithAuxPow {
                header: self.chain.get(hash).expect("a header held").header,
                aux_pow: self
                    .storage
                    .aux_pow(hash)
                    .expect("every header held but genesis has an AuxPoW"),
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
        let Some(target) = self
            .rules
            .next_target(self.config.genesis, parent, ancestor)
        else {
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

    /// Design §3.5 steps 1–3: the headers must chain from a block or header we hold, and each
    /// must pass [`Self::check_header`]: the prescribed target, the proof of work against it
    /// and a timestamp after its parent's. Each is stored as it passes, without its block's
    /// transactions. Those of the chain the node builds on are queued for their transaction
    /// lists (step 4). A header stamped too far ahead of the clock ends the listing there,
    /// with no penalty (design §6.3).
    pub(super) fn on_headers(&mut self, peer: PeerId, headers: Vec<HeaderWithAuxPow>, now: u64) {
        if self.on_interval_headers(peer, &headers, now) {
            return;
        }
        {
            let state = self.peers.get_mut(&peer).expect("checked by caller");
            if !state.headers_in_flight {
                return;
            }
            state.headers_in_flight = false;
        }
        let stop_hash = self.peers[&peer].headers_stop_hash;
        let full = headers.len() >= self.config.max_headers_per_reply;
        let cap = self.config.max_pending_headers_per_peer;
        let mut previous: Option<StoredHeader> = None;
        // Pending blocks of this listing that went back to the head of the peer's sync queue.
        let mut num_asked_again = 0;
        // The headers the page brings are written at once, however it ends: each write waits
        // for the disk.
        let mut writes = Vec::new();
        let page_end = 'page: {
            for HeaderWithAuxPow { header, aux_pow } in headers {
                let block_hash = header.hash();
                let parent = match previous {
                    Some(previous) => {
                        (header.parent_hash == previous.header.hash()).then_some(previous)
                    }
                    None => self.block_view(header.parent_hash),
                };
                let Some(parent) = parent else {
                    break 'page PageEnd::Fault(DisconnectReason::HeadersNotLinked);
                };
                let stored = match self.chain.get(block_hash).copied() {
                    Some(stored) => stored,
                    None => {
                        // A header in the page passes with its parent, so only the first
                        // one the node does not hold can leave the last final block: the
                        // walk is made once a page.
                        if writes.is_empty() && !self.chain.passes_header_floor(header.parent_hash)
                        {
                            break 'page PageEnd::BelowHeaderFloor;
                        }
                        let header_check = self.check_header(&header, &aux_pow, &parent, &|hash| {
                            self.block_view(hash)
                        });
                        match header_check {
                            Ok(()) => {}
                            Err(HeaderRefusal::Violation(reason)) => {
                                break 'page PageEnd::Fault(reason);
                            }
                            Err(HeaderRefusal::UnknownAncestor) => {
                                break 'page PageEnd::UnknownAncestor;
                            }
                        }
                        if self.config.is_too_new(header.timestamp, now) {
                            // Its descendants are stamped later still.
                            break 'page PageEnd::TooNew;
                        }
                        let (stored, write) = self.hold_header(
                            &header,
                            &aux_pow,
                            &parent,
                            ArrivalSource::Synced,
                            now,
                        );
                        writes.push(write);
                        if stop_hash == Some(block_hash) {
                            // The block the peer announced with a gap under it, now linked: it is
                            // relayed as a header announced with its parent held is (design §2.5
                            // step 2).
                            self.mark_known(peer, block_hash.0);
                            self.relay_header(&header, &aux_pow);
                        }
                        stored
                    }
                };
                previous = Some(stored);
                self.mark_known(peer, block_hash.0);
                // The peer is a source of what a pending block lacks.
                self.sync_pending_from(peer, block_hash, &mut num_asked_again);
                let state = self.peers.get_mut(&peer).expect("still connected");
                state.best_header_work = state.best_header_work.max(stored.total_work);
                state.last_header = Some(stored);
            }
            PageEnd::Taken
        };
        // Headers held already are not checked again and cost the peer no work, so pages of
        // them cannot keep a listing open without end. One asked up to a block goes on only
        // while its pages bring headers.
        let brings_nothing = stop_hash.is_some() && writes.is_empty();
        // A listing of the peer's chain may list headers another peer gave first, so it goes
        // on while each page of held headers ends at more work than the page before it, which
        // the headers held bound.
        let listed_work = self.peers[&peer].headers_listed_work;
        let stalls = stop_hash.is_none()
            && writes.is_empty()
            && previous.is_some_and(|last| last.total_work <= listed_work);
        if !writes.is_empty() {
            self.storage.write(writes);
        }
        let too_new = match page_end {
            PageEnd::Taken => false,
            PageEnd::TooNew => true,
            PageEnd::Fault(reason) => {
                self.disconnect(peer, reason, now);
                return;
            }
            PageEnd::BelowHeaderFloor => {
                // The listing hangs below the last final block (design §3.8). This node cut
                // it: no further page is asked for, and the work the peer claimed is not
                // checked. A listing of the peer's chain costs it nothing. One asked up to a
                // block the peer announced costs the point of a listing that did not reach
                // the block: the header that cut it was not checked, so without the point
                // such announcements would be free.
                if !self.charge_a_listing_that_missed_its_block(peer, stop_hash, now) {
                    return;
                }
                self.abandon_header_queue(peer);
                self.advance_sync(peer, now);
                return;
            }
            PageEnd::UnknownAncestor => {
                // The header's parent is held; an ancestor the difficulty rule reads is not.
                // No fault of the peer's: the sync ends here, and the peer's next
                // announcement of a heavier chain starts another.
                self.abandon_header_queue(peer);
                self.advance_sync(peer, now);
                return;
            }
        };
        if let Some(last) = previous {
            let last_hash = last.header.hash();
            if stop_hash.is_none() {
                let state = self.peers.get_mut(&peer).expect("still connected");
                state.listed_tip = Some(last_hash);
            }
            self.queue_bodies_to(peer, last_hash);
        }
        let backlog = self.sync_backlog(peer);
        let state = self.peers.get_mut(&peer).expect("still connected");
        if too_new {
            // No further page is asked for, and the work the peer claimed is not held against
            // it: the claim counts headers this node does not accept yet. They are listed
            // again when the peer next announces a block this node cannot link. The peer is
            // not `headers_synced`: it holds headers past the ones taken here.
        } else if full && stalls {
            // No further page is asked for. The work the peer claimed is not held against
            // it: a peer whose chain changed under the listing answers from a block further
            // down, with headers this node may hold. A block it announced while the listing
            // was open started none, as at any end: its next announcement of a block this
            // node cannot link asks for the headers up to that one.
        } else if full
            && !brings_nothing
            && let Some(last) = previous
        {
            state.headers_listed_work = last.total_work;
            if backlog < cap {
                let locator = self.chain.locator_from(last.header.hash());
                let deadline = self.config.sync_reply_deadline(now);
                let state = self.peers.get_mut(&peer).expect("still connected");
                state.headers_in_flight = true;
                state.headers_deadline = deadline;
                let stop_hash = state.headers_stop_hash;
                self.send(peer, Message::GetHeaders(GetHeaders { locator, stop_hash }));
            } else {
                // The next page is asked for once the backlog drains (`advance_sync`): the
                // headers stay no more than a page ahead of the blocks being fetched.
                state.headers_paused = true;
            }
        } else {
            // The listing ended. At the peer's head, the peer's header chain must hold the
            // work it claimed (design §3.8). A listing asked up to a block is not held to
            // that, whether it ended at the peer's head or at a page that brought nothing:
            // it says nothing of the peer's chain, and the block may be off it.
            state.headers_synced = true;
            let best = state.best_header_work.max(self.chain.head().total_work);
            if state.headers_stop_hash.is_none() && state.claimed_work > best {
                let claimed = state.claimed_work;
                self.disconnect(
                    peer,
                    DisconnectReason::WorkClaimUnmet { claimed, best },
                    now,
                );
                return;
            }
            // A listing asked up to a block the peer announced must reach it, by pages that
            // each bring a header.
            if !self.charge_a_listing_that_missed_its_block(peer, stop_hash, now) {
                return;
            }
        }
        self.advance_sync(peer, now);
    }

    /// Gives `peer` the bad point of a listing that ended without the header of the block it
    /// was asked up to, `stop_hash`, the block the peer announced (design §2.5 step 2). The
    /// block's own proof of work was of a target the peer chose (design §4.5 step 2), so what
    /// keeps such announcements from being free is this point. A listing of the peer's chain
    /// has no such block and costs nothing. Returns whether the peer is still connected.
    fn charge_a_listing_that_missed_its_block(
        &mut self,
        peer: PeerId,
        stop_hash: Option<BlockHash>,
        now: u64,
    ) -> bool {
        if stop_hash.is_some_and(|announced| !self.chain.contains(announced)) {
            self.minor_fault(peer, now);
        }
        self.peers.contains_key(&peer)
    }

    /// Queues with `peer`, for their transaction lists, the headers up to `tip` whose blocks
    /// are neither held nor being fetched from it, lowest first, if the chain that ends at
    /// `tip` has at least the work of the current one (design §3.5).
    pub(super) fn queue_bodies_to(&mut self, peer: PeerId, tip: BlockHash) {
        let has_the_work = self.chain.get(tip).is_some_and(|stored| {
            stored.status == BlockStatus::HeaderOnly
                && stored.total_work >= self.chain.head().total_work
        }) && self.may_follow(tip);
        if !has_the_work {
            return;
        }
        // Nothing is queued with the peer an interval is synced from: its lists are not asked
        // for meanwhile (`advance_sync`), and headers left in its queue would pass for a
        // sync by signatures under way when the interval ends. It is synced from once the
        // interval ends instead, as for a block it announced whose parent the node lacks.
        let syncs_an_interval = self.is_syncing_interval_from(peer);
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        if syncs_an_interval {
            state.announced_during_interval = true;
            return;
        }
        let queued: HashSet<BlockHash> = state
            .header_queue
            .iter()
            .chain(&state.tx_hashes_in_flight)
            .map(|stored| stored.header.hash())
            .collect();
        let mut missing = Vec::new();
        let mut current = tip;
        while let Some(stored) = self.chain.get(current)
            && stored.status == BlockStatus::HeaderOnly
            && !self.pending.contains(current)
            && !queued.contains(&current)
        {
            missing.push(*stored);
            current = stored.header.parent_hash;
        }
        // A peer lacks the old blocks of a chain that is not its own too: queued, they would
        // hold back those of its own chain.
        let state = self.peers.get(&peer).expect("checked above");
        if let Some(lowest) = missing.last()
            && state.has_pruned(&lowest.header)
            && !self
                .listed_from(peer, lowest.height)
                .contains(&lowest.header.hash())
        {
            return;
        }
        let state = self.peers.get_mut(&peer).expect("checked above");
        state.header_queue.extend(missing.into_iter().rev());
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
            // Asked for before the node stopped following its chain (design §4.10, §5.6):
            // the list is not read, and one the reply lacks is not asked for again.
            if !self.chain.passes_follow_floor(block_hash) {
                continue;
            }
            let Some(tx_list) = lists.remove(&block_hash) else {
                expected.push_front(queued);
                self.tx_lists_not_found(peer, expected, &lists, now);
                break;
            };
            if let Some(state) = self.peers.get_mut(&peer) {
                state.tx_lists_retry_at = 0;
            }
            let aux_pow = self
                .storage
                .aux_pow(block_hash)
                .expect("a queued header is stored with its AuxPoW");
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
            match outcome {
                BlockOutcome::Known | BlockOutcome::Accepted => {}
                BlockOutcome::Rejected | BlockOutcome::TooNew | BlockOutcome::BelowHeaderFloor => {
                    // Its descendants cannot be accepted either.
                    self.abandon_header_queue(peer);
                    break;
                }
                BlockOutcome::PendingCapReached => {
                    if let Some(state) = self.peers.get_mut(&peer) {
                        expected.push_front(queued);
                        // A block of this reply may have moved the decided block: what left
                        // it is not put back.
                        while let Some(queued) = expected.pop_back() {
                            if self.chain.passes_follow_floor(queued.header.hash()) {
                                state.header_queue.push_front(queued);
                            }
                        }
                    }
                    break;
                }
                BlockOutcome::UnknownParent => {
                    // Its parent is a pending block this node forgot since the header was
                    // queued, by age or past the held-bytes cap (§4.5 step 8): no fault of
                    // the peer's. The sync ends here; the peer's next announcement of a
                    // heavier chain starts another.
                    self.abandon_header_queue(peer);
                    break;
                }
            }
            if !self.peers.contains_key(&peer) {
                return;
            }
        }
        self.advance_sync(peer, now);
    }

    /// Whether a peer that follows the rules may have pruned the block of `header` at `now`: the
    /// block is at least as old as the time finality takes. A pruned node keeps the blocks of
    /// twice that time (design §5.6), so it still holds a younger one unless blocks came at
    /// twice their pace. On a node with no finality windows none may be: it does not know
    /// what the network's nodes keep.
    fn may_be_pruned(&self, header: &BlockHeader, now: u64) -> bool {
        self.config.finality.is_some_and(|finality| {
            // Saturating is the safe side: a block stamped ahead of the clock is not old.
            now.saturating_sub(header.timestamp) >= finality.secs_to_final()
        })
    }

    /// The blocks from `lowest` up of the chain `peer` listed as its own, which it validated: a
    /// list it lacks of such a block is one it had. One walk down that chain.
    fn listed_from(&self, peer: PeerId, lowest: Height) -> HashSet<BlockHash> {
        let listed_tip = self.peers.get(&peer).and_then(|state| state.listed_tip);
        listed_tip.map_or_else(HashSet::new, |tip| self.chain.chain_down_to(tip, lowest))
    }

    /// A `BlockTxHashes` reply of `peer` lacked the list of the first of `unanswered_headers`, the
    /// headers asked for that are not handled yet, in chain order; `lists` are those of the
    /// reply not handled yet (design §3.5 step 4). The headers go back to the head of the
    /// peer's queue, and what follows depends on the block:
    ///
    /// - One that may be pruned ([`Self::may_be_pruned`]), on the chain the peer listed as its
    ///   own: the peer pruned it, which is no fault. It is asked for no block up to the
    ///   highest it lacks so, and its queue waits for another peer to give them. Blocks that
    ///   old of a chain it did not list leave the queue, with those after them.
    /// - One that may be pruned, which the peer did not list so: it may be syncing itself and
    ///   hold the header alone. Its queue is dropped and its own chain asked for, which
    ///   queues the block again if the peer validated it. While another listing is under way
    ///   its chain cannot be asked for: the list is asked for again after the wait below.
    /// - A younger one: the peer may be fetching the list itself, since a header is relayed
    ///   before its block is fetched. It is asked again after `TX_LIST_RETRY_WAIT_SECS`, and
    ///   gets a bad point (design §4.8), so one that never has the list is disconnected: no
    ///   count of retries ends the asking.
    ///
    /// Those whose chain has less work than the current one by now, or
    /// is one the node no longer follows (design §4.10, §5.6), leave the queue
    /// instead, as any queued do, and cost the peer no bad point.
    fn tx_lists_not_found(
        &mut self,
        peer: PeerId,
        unanswered_headers: VecDeque<StoredHeader>,
        lists: &HashMap<BlockHash, Vec<TxListEntry>>,
        now: u64,
    ) {
        let lacking_old_headers: Vec<StoredHeader> = unanswered_headers
            .iter()
            .filter(|queued| {
                !lists.contains_key(&queued.header.hash())
                    && self.may_be_pruned(&queued.header, now)
            })
            .copied()
            .collect();
        // Saturating is the safe side of a local timer.
        let retry_at = now.saturating_add(TX_LIST_RETRY_WAIT_SECS);
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        let lacking = unanswered_headers
            .front()
            .expect("the header whose list the reply lacked is among those unanswered")
            .header;
        let lacks_the_list_of = lacking.hash();
        for queued in unanswered_headers.into_iter().rev() {
            // One asked for before the node stopped following its chain is asked for no more.
            if self.chain.passes_follow_floor(queued.header.hash()) {
                state.header_queue.push_front(queued);
            }
        }
        // Those were asked for when the queue was last looked through, so that pass did not
        // see them: this one looks through the queue whatever the head's work.
        state.header_queue_pruned_at_work = Work::ZERO;
        self.drop_queued_headers_without_the_work(peer);
        let state = self.peers.get_mut(&peer).expect("checked above");
        let is_still_queued = state
            .header_queue
            .front()
            .is_some_and(|queued| queued.header.hash() == lacks_the_list_of);
        if !is_still_queued {
            // Its chain fell below ours or is no longer followed: there is no list to ask
            // for again. The reply was read up to that list, so it says nothing of the
            // headers left in the queue: they are asked for with no wait, and the peer gets
            // no bad point.
            return;
        }
        if !self.may_be_pruned(&lacking, now) {
            // A peer that announced or listed a header is asked for its list, and each reply
            // that lacks it is a minor fault: one that never has the lists is disconnected,
            // and the sync does not wait on it for good.
            self.minor_fault(peer, now);
            if let Some(state) = self.peers.get_mut(&peer) {
                state.tx_lists_retry_at = retry_at;
            }
            return;
        }
        self.record_pruned(peer, &lacking_old_headers);
        let state = self.peers.get_mut(&peer).expect("checked above");
        if state.pruned_first_queued() || state.first_queued() != Some(lacks_the_list_of) {
            return;
        }
        if state.headers_in_flight {
            state.tx_lists_retry_at = retry_at;
            return;
        }
        self.abandon_header_queue(peer);
        self.request_headers(peer, None, now);
    }

    /// Records that `peer` pruned those of `lacking_headers`, old blocks whose lists it lacked,
    /// that it listed as its own chain's, and takes out of its queue the blocks that old it
    /// did not list, with those after them: they would hold back the ones it kept.
    fn record_pruned(&mut self, peer: PeerId, lacking_headers: &[StoredHeader]) {
        let state = self.peers.get(&peer).expect("checked by caller");
        let queued_heights = state.header_queue.iter().map(|queued| queued.height);
        let Some(lowest) = queued_heights.min() else {
            return;
        };
        let listed = self.listed_from(peer, lowest);
        let highest_pruned = lacking_headers
            .iter()
            .filter(|lacking| listed.contains(&lacking.header.hash()))
            .map(|lacking| lacking.header.timestamp)
            .max();
        let state = self.peers.get_mut(&peer).expect("checked by caller");
        state.pruned_through_timestamp = state.pruned_through_timestamp.max(highest_pruned);
        let mut dropped = HashSet::new();
        // A header is queued after its parent, so one pass finds those after a dropped one.
        for queued in std::mem::take(&mut state.header_queue) {
            let block_hash = queued.header.hash();
            if dropped.contains(&queued.header.parent_hash)
                || (state.has_pruned(&queued.header) && !listed.contains(&block_hash))
            {
                dropped.insert(block_hash);
            } else {
                state.header_queue.push_back(queued);
            }
        }
    }

    /// Drops from the head of the queue of a peer that pruned their blocks the headers whose
    /// blocks the node got from others, so that the peer is asked for those after them. A block
    /// still being fetched does not count: that fetch can fail. Not while an interval is
    /// synced from proofs: the queue waits for its end, since the lists asked for would move
    /// the head the interval starts at.
    fn drop_queued_headers_given_by_others(&mut self, peer: PeerId) {
        if self.interval_sync.is_some() {
            return;
        }
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        while state.pruned_first_queued()
            && let Some(first) = state.first_queued()
            && self
                .chain
                .get(first)
                .is_some_and(|stored| stored.status != BlockStatus::HeaderOnly)
        {
            state.header_queue.pop_front();
        }
    }

    /// Logs a warning when a sync waits for a block its peer pruned and no peer that listed the
    /// block is left to ask for it: the node stands still until one that kept it connects or
    /// lists it. It warns again only once it waits for another block.
    pub(super) fn warn_of_a_block_no_peer_gives(&mut self) {
        if self.interval_sync.is_some() {
            return;
        }
        let Some(waited_for) = self
            .peers
            .values()
            .filter(|state| state.waits_for_a_pruned_block())
            .filter_map(|state| state.header_queue.front())
            .min_by_key(|queued| (queued.height, queued.header.hash()))
        else {
            return;
        };
        let height = waited_for.height;
        let block_hash = waited_for.header.hash();
        if self.block_no_peer_gives == Some(block_hash) {
            return;
        }
        // A pending block is being fetched, a peer that owes headers may list it, and one that
        // has it queued is asked.
        let may_be_given = self.pending.contains(block_hash)
            || self.peers.values().any(|state| {
                state.headers_in_flight
                    || (!state.has_pruned(&waited_for.header)
                        && state
                            .header_queue
                            .iter()
                            .chain(&state.tx_hashes_in_flight)
                            .any(|queued| queued.header.hash() == block_hash))
            });
        if may_be_given {
            return;
        }
        warn!(target: "producer::peers", %height, block = %block_hash, "{NO_PEER_GIVES_BLOCK}");
        self.block_no_peer_gives = Some(block_hash);
    }

    /// Forgets the headers queued from a peer's sync.
    fn abandon_header_queue(&mut self, peer: PeerId) {
        if let Some(state) = self.peers.get_mut(&peer) {
            state.abandon_header_queue();
        }
    }

    /// Takes out of a peer's queue the headers no chain of which, among those queued, has the
    /// work of the current one: nothing is asked for a chain with less (design §3.5 step 4).
    /// They were queued when theirs had the work, and the head moved since. A queue can hold
    /// several chains, so each header is judged by the most work queued on top of it, not by
    /// the queue's end. It looks through the queue once each time the node's chain gained
    /// work, and when headers asked for are put back in it (`tx_lists_not_found`).
    fn drop_queued_headers_without_the_work(&mut self, peer: PeerId) {
        let head_work = self.chain.head().total_work;
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        if state.header_queue_pruned_at_work >= head_work {
            return;
        }
        state.header_queue_pruned_at_work = head_work;
        let first_queued = state.first_queued();
        // A header is queued after its parent, so one pass from the end knows, at each
        // header, the most work of the headers queued on top of it.
        let mut most_work_on: HashMap<BlockHash, Work> = HashMap::new();
        let mut kept = VecDeque::with_capacity(state.header_queue.len());
        while let Some(queued) = state.header_queue.pop_back() {
            let work = most_work_on
                .get(&queued.header.hash())
                .map_or(queued.total_work, |on_it| queued.total_work.max(*on_it));
            let on_parent = most_work_on
                .entry(queued.header.parent_hash)
                .or_insert(work);
            *on_parent = work.max(*on_parent);
            if work >= head_work {
                kept.push_front(queued);
            }
        }
        state.header_queue = kept;
        state.end_wait_if_first_queued_changed(first_queued);
    }

    /// Drives a peer's sync: requests the transaction lists of queued headers, then transactions
    /// block by block (design §3.5 step 4), and resumes a paused header sync once the backlog
    /// drained. Every caller is a step of the peer's sync, so a peer found idle here has just
    /// finished it.
    pub(super) fn advance_sync(&mut self, peer: PeerId, now: u64) {
        if !self.peers.contains_key(&peer) {
            return;
        }
        let cap = self.config.max_pending_headers_per_peer;

        // Transaction lists, one request at a time. None is asked of the peer an interval is
        // synced from: its reply would be taken for the interval's (`request_headers`).
        let syncs_an_interval = self.is_syncing_interval_from(peer);
        self.drop_queued_headers_without_the_work(peer);
        self.drop_queued_headers_given_by_others(peer);
        let state = self.peers.get(&peer).expect("checked above");
        // The queue can hold a second chain behind the first, from a block the peer pruned.
        let count = state
            .header_queue
            .iter()
            .take(MAX_BLOCKS_PER_TX_HASHES_REQUEST)
            .take_while(|queued| !state.has_pruned(&queued.header))
            .count();
        if state.tx_hashes_in_flight.is_empty()
            && count > 0
            && !syncs_an_interval
            && self.pending.count_from(peer) < cap
            && state.tx_lists_retry_at <= now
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
            let stop_hash = state.headers_stop_hash;
            self.send(peer, Message::GetHeaders(GetHeaders { locator, stop_hash }));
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

#[cfg(test)]
#[path = "header_sync_test.rs"]
mod header_sync_test;
