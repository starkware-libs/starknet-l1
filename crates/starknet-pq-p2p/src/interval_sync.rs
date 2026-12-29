//! Syncing one interval from proofs (design §8.5, steps 1 to 6): a node that is
//! behind takes the blocks of a peer's next interval without the signatures of the
//! transactions the proof covers. Part of [`Node`].
//!
//! The node asks a peer for the ranges after its head, which is where its proven chain ends.
//! From the listing it then fetches, from the same peer, the headers up to the listing's end,
//! each block's transaction hashes, the covered transactions as bodies and the others whole. All
//! of it is held in memory. Once it is complete the node executes the blocks on a copy of its
//! state that lives in memory, derives the entries from the blocks' transaction lists, folds
//! them onto the output its proven chain ends with, and asks for the proof to be verified with
//! the result, which is not done while the node handles an event
//! ([`crate::node::Action::VerifyProof`]). Only when it is told that the proof verifies is
//! anything written: the blocks, their state, the ranges and the proof, in one write.
//!
//! A peer whose chain proof ends further than one reply of ranges reaches lists its first
//! ranges without it (design §8.5). The node then asks that peer for the digests of the ranges
//! up to the proof and has the proof verified with them before it fetches a block; the ranges
//! of this interval, and of those that follow under the same proof, are then checked against
//! their digests, and each interval is written as soon as it is complete.
//!
//! One interval is synced at a time, from one peer: the peer that listed the ranges sent the
//! proof, so a failure is that peer's.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::Hash;

use crate::block::HeaderWithAuxPow;
use crate::executor::{Executor, SignedBody};
use crate::hash::{Address, BlockHash, TxHash};
use crate::merkle::tx_list_root;
use crate::message::{
    BlockTxHashesReply, BodiesReply, GetHeaders, MAX_BLOCKS_PER_TX_HASHES_REQUEST,
    MAX_TX_HASHES_PER_REQUEST, Message,
};
use crate::node::fast_sync::{
    ExtendProvenChainError, RangesProof, chain_proof_at_end, check_listed_entries,
    count_interval_txs, count_of, derive_proven_range, output_after, proven_chain_writes,
};
use crate::node::{DisconnectReason, HeaderRefusal, Node, touched_address};
use crate::peer::Peer;
use crate::proof_check::ProofCheckId;
use crate::proof_coverage::is_covered;
use crate::proven_range::ProvenRange;
use crate::proven_ranges_reply::ProvenRangesReply;
use crate::range_digests_reply::RangeDigestsReply;
use crate::release_outcome::ReleaseListEntry;
use crate::release_phase::LEAST_KEY;
use crate::rules::ConsensusRules;
use crate::signature_type::SignatureTypeTotals;
use crate::storage::{
    AccountPolicyState, AccountRecord, Arrival, ArrivalSource, BlockStatus, BlockTx, ChainHead,
    DelayedTransfer, DelayedTransferKey, StateRow, StateRowKey, StateStorage, Storage,
    StoredHeader, WatcherState, WriteOp,
};
use crate::transaction::{Transaction, TxBody};
use crate::tx_list_entry::TxListEntry;
use crate::units::PeerId;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_pow::aux_pow::AuxPow;

/// Most blocks of one interval a node syncs from proofs. The caps on an interval's
/// entries and transactions do not bound its blocks: empty ones add neither. A node holds an
/// interval's headers in memory until it verifies, so it takes no more than this, and lists no
/// more to a peer unless one range alone spans more; such an interval is synced by its
/// signatures. Provisional (design §8.11).
pub const MAX_INTERVAL_BLOCKS: usize = 16_384;

/// How long the node waits for each reply of an interval's sync, the listing's included, in
/// seconds (design §8.10). Longer than a sync by signatures waits: a reply can be a bulk one,
/// such as a listing of up to about 4 MB, and one that comes late loses the whole interval,
/// which the next peer serves again from its start.
pub(super) const INTERVAL_REPLY_TIMEOUT_SECS: u64 = 30;

/// Most syncs of an interval the node starts at one head (design §8.5, "Another peer before
/// signatures"), but for those that end with an empty listing within
/// [`EMPTY_LISTINGS_FREE_SECS`]. Past it the node syncs by signatures, so a peer that connects
/// again and again, claiming more work, holds that sync back for at most that long and this many
/// syncs after it, about four minutes of replies that never come.
pub(super) const MAX_INTERVAL_SYNCS_PER_HEAD: usize = 8;

/// For how long after the first sync of an interval at a head a peer that lists nothing does not
/// count toward [`MAX_INTERVAL_SYNCS_PER_HEAD`], in seconds: as long as that many replies that
/// never come take. A pruned node lists nothing, at once, and any number of them may be asked
/// before the first node that holds the bodies.
pub(super) const EMPTY_LISTINGS_FREE_SECS: u64 =
    MAX_INTERVAL_SYNCS_PER_HEAD as u64 * INTERVAL_REPLY_TIMEOUT_SECS;

/// Most transaction hashes the node waits for at once, bodies and whole transactions each: 16
/// requests' worth.
const MAX_TX_HASHES_AWAITED: usize = 16 * MAX_TX_HASHES_PER_REQUEST;

/// A block of the interval, held in memory.
struct IntervalBlock {
    block_hash: BlockHash,
    stored: StoredHeader,
    aux_pow: AuxPow,
    /// The block's transaction list, once the peer sent it: each hash with the public keys of
    /// the block's copy.
    tx_list: Vec<TxListEntry>,
}

/// What the node waits for from the peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The listing of the interval.
    Listing,
    /// The digests of the ranges up to the end of the peer's chain proof, with that proof: the
    /// peer listed the interval's ranges without a proof, and the node holds no proof ahead of
    /// it.
    Digests,
    /// Nothing for now: the node waits to be told whether the proof the digests came with,
    /// which it asked to have verified under this name, verifies. The headers are asked for
    /// then.
    DigestsVerdict(ProofCheckId),
    /// The headers up to the listing's end.
    Headers,
    /// The transaction hashes of the blocks.
    TxHashes,
    /// The bodies of the covered transactions, and the others whole.
    Transactions,
    /// Nothing more: the interval is complete, and the node waits to be told whether the
    /// listing's proof verifies ([`Node::on_proof_verdict`]).
    Verdict,
}

/// A complete interval whose proof is being verified.
struct IntervalCheck {
    check: ProofCheckId,
    /// The output the proof must have.
    output: ProofOutput,
    derived: DerivedInterval,
}

/// What the node derived of a complete interval, the blocks executed: what it writes once the
/// interval's ranges are known to be proven.
struct DerivedInterval {
    derived_ranges: Vec<ProvenRange>,
    /// The writes of executing each block, in order, on the state the blocks before it
    /// reached.
    block_writes: Vec<Vec<WriteOp>>,
    /// Each delayed transfer the release phase of each block examined, in order, with its
    /// hash and local effect, including a new deadline for each reschedule.
    block_releases: Vec<Vec<ReleaseListEntry>>,
    /// What the transactions of all the blocks came to, by what signed them.
    signature_type_totals: SignatureTypeTotals,
    /// The executor that executed the blocks: its cache of account records is the state
    /// after the interval.
    executor: Executor,
    /// [`Node::num_proven_head_changes`] when the interval was derived.
    num_proven_head_changes: u64,
}

/// The syncs of an interval started at one head, and the peers that declined one there (design
/// §8.5, "Another peer before signatures"). A head that moves forgets them.
pub(crate) struct IntervalAttempts {
    /// The head the syncs started at.
    head: BlockHash,
    /// When the first sync at `head` started, in seconds since the Unix epoch; `None` before it.
    first_started_at: Option<u64>,
    /// Syncs started at `head`, but for those an empty listing ended within
    /// [`EMPTY_LISTINGS_FREE_SECS`]: at most [`MAX_INTERVAL_SYNCS_PER_HEAD`].
    num_counted: usize,
    /// The connected peers that gave no interval starting at `head`: each listed nothing, not in
    /// time, or an interval the node does not take.
    declined: HashSet<PeerId>,
}

impl IntervalAttempts {
    /// No sync started, at `head`.
    pub(crate) fn at(head: BlockHash) -> Self {
        Self {
            head,
            first_started_at: None,
            num_counted: 0,
            declined: HashSet::new(),
        }
    }

    /// Counts a sync that starts at `now`.
    fn count_start(&mut self, now: u64) {
        self.first_started_at.get_or_insert(now);
        // At most `MAX_INTERVAL_SYNCS_PER_HEAD`, which `interval_syncs_left` checked.
        self.num_counted += 1;
    }

    /// Takes the sync that an empty listing ended at `now` out of the count, unless it came too
    /// long after the first one at the head started.
    fn uncount_empty_listing(&mut self, now: u64) {
        let first_started_at = self
            .first_started_at
            .expect("the sync the listing ended was counted when it started");
        // Saturating is the safe side of a local timer.
        if now < first_started_at.saturating_add(EMPTY_LISTINGS_FREE_SECS) {
            self.num_counted = self
                .num_counted
                .checked_sub(1)
                .expect("the sync the listing ended was counted when it started");
        }
    }

    /// Forgets `peer`, which left.
    pub(crate) fn forget(&mut self, peer: PeerId) {
        self.declined.remove(&peer);
    }

    /// The attempts at `head`: these, or none if they were made at another head.
    fn moved_to(&mut self, head: BlockHash) -> &mut Self {
        if self.head != head {
            *self = Self::at(head);
        }
        self
    }
}

/// The interval a node is syncing from proofs.
pub(crate) struct IntervalSync {
    pub(super) peer: PeerId,
    /// The node's head when it asked: the block the interval starts after.
    after: BlockHash,
    stage: Stage,
    /// When the node stops waiting for what it asked last, in seconds since the Unix epoch.
    deadline: u64,
    /// The last block of each range the peer listed, once it did: the interval. Those it listed
    /// without a proof are cut to the ones the node's proof ahead covers before a block is
    /// fetched.
    range_ends: Vec<BlockHash>,
    /// The format and the bytes of the proof the peer listed the ranges with; `None` for
    /// ranges it listed without one, which the node takes under the proof ahead it holds of
    /// the peer.
    proof: Option<(u8, ProofBytes)>,
    /// The interval's blocks so far, in chain order.
    blocks: Vec<IntervalBlock>,
    /// The same blocks' headers by hash, for the rules that read an ancestor.
    views: HashMap<BlockHash, StoredHeader>,
    /// How many of `blocks`, from the first, have their transaction hashes.
    num_with_tx_hashes: usize,
    /// The range of the listing that the next block to get its transaction hashes belongs to,
    /// by its index.
    range_index: usize,
    /// How many transaction hashes the blocks hold so far, over all the ranges: at most
    /// [`MAX_INTERVAL_TXS`](crate::interval_size::MAX_INTERVAL_TXS).
    num_txs: u64,
    /// The blocks whose transaction hashes were asked for and not answered yet.
    tx_hashes_asked: Vec<BlockHash>,
    bodies: HashMap<TxHash, TxBody>,
    /// The transactions the proof does not cover, each with its signature verified.
    transactions: HashMap<TxListEntry, Transaction>,
    bodies_to_ask: VecDeque<TxHash>,
    /// The entries whose copies the node asks for, signed by the keys each names.
    transactions_to_ask: VecDeque<TxListEntry>,
    bodies_awaited: HashSet<TxHash>,
    transactions_awaited: HashSet<TxListEntry>,
    /// What was derived of the interval, while the node waits for the verdict of its proof.
    check: Option<IntervalCheck>,
}

impl IntervalSync {
    /// Whether the node waits to be told whether a proof verifies, and for nothing of the
    /// peer.
    const fn awaits_verdict(&self) -> bool {
        matches!(self.stage, Stage::Verdict | Stage::DigestsVerdict(_))
    }

    /// Whether the peer gave a header of the interval, which the node checked as it checks
    /// a synced header (design §3.5 step 1).
    pub(crate) fn holds_a_header(&self) -> bool {
        !self.blocks.is_empty()
    }

    /// The last block held, or the block the interval starts after.
    fn last_hash(&self) -> BlockHash {
        self.blocks
            .last()
            .map_or(self.after, |block| block.block_hash)
    }

    /// Where the listing ends; `None` before the peer listed the interval.
    fn end(&self) -> Option<BlockHash> {
        self.range_ends.last().copied()
    }

    /// Whether every transaction of the interval is held.
    fn holds_every_transaction(&self) -> bool {
        self.bodies_to_ask.is_empty()
            && self.transactions_to_ask.is_empty()
            && self.bodies_awaited.is_empty()
            && self.transactions_awaited.is_empty()
    }
}

/// How the sync of an interval ended without the interval.
enum IntervalEnd {
    /// The peer lists nothing: it declined the interval as in [`Self::NotTaken`], and at no cost
    /// to the node, which goes on to the next peer however many said so
    /// ([`EMPTY_LISTINGS_FREE_SECS`]).
    NothingListed,
    /// The node could not take the interval, by no fault it can lay on the peer: the peer did not
    /// list it in time, the interval is one this node does not sync from proofs, or a block
    /// of it is not valid, which the sync by signatures is left to judge. The peer declined
    /// the interval: another is asked, and once none is left every peer is synced from by
    /// signatures (design §8.5, "Another peer before signatures").
    NotTaken,
    /// The peer sent what no honest peer sends: it is disconnected.
    Fault(DisconnectReason),
    /// The peer sent a transaction of the interval whose authorization does not verify: it is
    /// banned (design §4.8).
    InvalidAuthorization,
}

/// The state the interval's blocks are executed on: the rows they wrote so far, in memory,
/// over the node's state.
struct IntervalState<'a, S> {
    base: &'a S,
    /// The rows the blocks wrote, without those of the queue of delayed transfers.
    rows: HashMap<StateRowKey, StateRow>,
    /// The delayed transfers that the blocks queued and that still wait.
    queued: BTreeMap<DelayedTransferKey, DelayedTransfer>,
    /// The blocks released every row of the node's queue before this key, and none from it on: a
    /// block releases transfers from the front of the queue and leaves none between them.
    base_queue_start: DelayedTransferKey,
}

impl<'a, S: StateStorage> IntervalState<'a, S> {
    /// The state before the interval's first block: the node's.
    fn new(base: &'a S) -> Self {
        Self {
            base,
            rows: HashMap::new(),
            queued: BTreeMap::new(),
            base_queue_start: LEAST_KEY,
        }
    }

    /// Adds the state rows among `writes`, those of the interval's next block.
    fn add_block(&mut self, writes: &[WriteOp]) {
        for write in writes {
            let WriteOp::PutStateRow(row) = write else {
                continue;
            };
            match row {
                StateRow::DelayedTransfer(key, Some(delayed_transfer)) => {
                    self.queued.insert(*key, delayed_transfer.clone());
                }
                StateRow::DelayedTransfer(key, None) => {
                    self.queued.remove(key);
                    let next_key = key
                        .successor()
                        .expect("the sequence number of a row is below u64::MAX");
                    self.base_queue_start = self.base_queue_start.max(next_key);
                }
                StateRow::Account(..)
                | StateRow::AccountPolicyState(..)
                | StateRow::DelayedSequence(_)
                | StateRow::Watcher(..) => {
                    self.rows.insert(row.key(), row.clone());
                }
            }
        }
    }
}

impl<S: StateStorage> StateStorage for IntervalState<'_, S> {
    fn account(&self, address: Address) -> AccountRecord {
        match self.rows.get(&StateRowKey::Account(address)) {
            Some(StateRow::Account(_, record)) => record.clone(),
            _ => self.base.account(address),
        }
    }

    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        match self.rows.get(&StateRowKey::AccountPolicyState(address)) {
            Some(StateRow::AccountPolicyState(_, policy_state)) => policy_state.clone(),
            _ => self.base.account_policy_state(address),
        }
    }

    fn watcher(&self, address: Address) -> WatcherState {
        match self.rows.get(&StateRowKey::Watcher(address)) {
            Some(StateRow::Watcher(_, watcher)) => watcher.clone(),
            _ => self.base.watcher(address),
        }
    }

    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        let first_at_base = self
            .base
            .first_delayed_transfer(from.max(self.base_queue_start));
        if let Some((key, delayed_transfer)) = self.queued.range(from..).next()
            && first_at_base
                .as_ref()
                .is_none_or(|(base_key, _)| key <= base_key)
        {
            return Some((*key, delayed_transfer.clone()));
        }
        first_at_base
    }

    fn next_delayed_sequence_number(&self) -> u64 {
        match self.rows.get(&StateRowKey::DelayedSequence) {
            Some(StateRow::DelayedSequence(next_sequence_number)) => *next_sequence_number,
            _ => self.base.next_delayed_sequence_number(),
        }
    }
}

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Starts the sync from `peer`, whose chain holds more work than the node's, or which
    /// announced a block on headers the node does not hold while an interval synced (design
    /// §3, §8.5): of its next interval from proofs, if the node has a verifier and its proven
    /// chain ends at its head, and by signatures otherwise. A peer that declined an interval at
    /// the head waits while another peer may give one; once none may, or once
    /// [`MAX_INTERVAL_SYNCS_PER_HEAD`] syncs counted at the head, it is synced from by
    /// signatures. While an interval is being synced no other sync starts: those peers are
    /// asked when it ends. And no interval starts while a sync by signatures is under way with
    /// any peer.
    pub(crate) fn start_sync_with(&mut self, peer: PeerId, now: u64) {
        if self.interval_sync.is_some() {
            return;
        }
        // An interval starts at the head, which a sync by signatures under way would move.
        // One that waits for a block its peer pruned moves nothing, and goes on waiting until
        // the interval ends (`drop_queued_headers_given_by_others`).
        let syncs_by_signatures = self.peers.values().any(Peer::is_sync_moving);
        let may_sync_an_interval = self.proof_verifier.is_some()
            && self.chain.head().hash == self.proven_head().end
            && !syncs_by_signatures
            && self.interval_syncs_left();
        if may_sync_an_interval && !self.declined_an_interval(peer) {
            // A peer that announced a block stays marked: if it declines, the node still syncs
            // from it.
            self.start_interval_sync(peer, now);
        } else if may_sync_an_interval && self.another_peer_may_list(peer) {
            // It gave no interval at this head: it waits while another peer may give one.
        } else {
            self.request_headers(peer, None, now);
            if let Some(state) = self.peers.get_mut(&peer) {
                state.announced_during_interval = false;
            }
        }
    }

    /// Whether `peer` gave no interval starting at the head ([`IntervalEnd::NotTaken`],
    /// [`IntervalEnd::NothingListed`]).
    fn declined_an_interval(&self, peer: PeerId) -> bool {
        let attempts = &self.interval_attempts;
        attempts.head == self.chain.head().hash && attempts.declined.contains(&peer)
    }

    /// Whether the node may start another sync of an interval at the head: fewer than
    /// [`MAX_INTERVAL_SYNCS_PER_HEAD`] counted there.
    fn interval_syncs_left(&self) -> bool {
        let attempts = &self.interval_attempts;
        attempts.head != self.chain.head().hash
            || attempts.num_counted < MAX_INTERVAL_SYNCS_PER_HEAD
    }

    /// Records that `peer` gave no interval starting at the head, if the sync that just ended
    /// started there. One that started at a head a block has since moved off declined nothing
    /// at the new head, and is not recorded.
    fn decline_interval(&mut self, peer: PeerId) {
        // `start_interval_sync` moved the attempts to the head the sync started at, and nothing
        // moves them while it is under way.
        if self.interval_attempts.head == self.chain.head().hash {
            self.interval_attempts.declined.insert(peer);
        }
    }

    /// Whether a peer other than `peer` holds more work, or announced a block while an
    /// interval synced, and has not declined an interval at the head: one the node may still
    /// sync an interval from before it syncs by signatures. Not one whose sync waits for a
    /// block it pruned: it is asked for no interval ([`Self::start_deferred_syncs`]).
    fn another_peer_may_list(&self, peer: PeerId) -> bool {
        let head_work = self.chain.head().total_work;
        self.peers.iter().any(|(other, state)| {
            *other != peer
                && state.is_handshaken()
                && (state.claimed_work > head_work || state.announced_during_interval)
                && !self.declined_an_interval(*other)
                && !state.waits_for_a_pruned_block()
        })
    }

    /// Asks `peer` for the ranges after the node's head.
    fn start_interval_sync(&mut self, peer: PeerId, now: u64) {
        let after = self.chain.head().hash;
        self.interval_attempts.moved_to(after).count_start(now);
        self.interval_sync = Some(IntervalSync {
            peer,
            after,
            stage: Stage::Listing,
            deadline: interval_reply_deadline(now),
            range_ends: Vec::new(),
            proof: None,
            blocks: Vec::new(),
            views: HashMap::new(),
            num_with_tx_hashes: 0,
            range_index: 0,
            num_txs: 0,
            tx_hashes_asked: Vec::new(),
            bodies: HashMap::new(),
            transactions: HashMap::new(),
            bodies_to_ask: VecDeque::new(),
            transactions_to_ask: VecDeque::new(),
            bodies_awaited: HashSet::new(),
            transactions_awaited: HashSet::new(),
            check: None,
        });
        self.send(peer, Message::GetProvenRanges(after));
        // Block production stops while an interval is being synced (design §3.7).
        self.rebuild_template(now);
    }

    /// The interval sync, taken out of the node, if `peer` is its peer and it waits for
    /// `stage`. The caller puts it back ([`Self::continue_interval`]) or ends it.
    fn take_interval_sync(&mut self, peer: PeerId, stage: Stage) -> Option<IntervalSync> {
        if self
            .interval_sync
            .as_ref()
            .is_some_and(|sync| sync.peer == peer && sync.stage == stage)
        {
            self.interval_sync.take()
        } else {
            None
        }
    }

    /// Puts the sync back, or ends it as `result` says.
    fn continue_interval(&mut self, sync: IntervalSync, result: Result<(), IntervalEnd>, now: u64) {
        match result {
            Ok(()) => self.interval_sync = Some(sync),
            Err(end) => self.end_interval_sync(sync.peer, end, now),
        }
    }

    /// Whether the node is syncing an interval from `peer`.
    pub(crate) fn is_syncing_interval_from(&self, peer: PeerId) -> bool {
        self.interval_sync
            .as_ref()
            .is_some_and(|sync| sync.peer == peer)
    }

    /// Ends a sync that did not commit its interval: the peer is disconnected for a fault,
    /// and otherwise marked as having declined an interval at the head. The syncs that waited
    /// for this one start: an interval from a peer that has not declined one, and by
    /// signatures once every peer has, the peers that declined with them (design §8.5 step 6).
    /// A peer that left while the node waited for the verdict is neither. A proof ahead the
    /// node holds of the peer is stalled from then on.
    fn end_interval_sync(&mut self, peer: PeerId, end: IntervalEnd, now: u64) {
        self.interval_sync = None;
        // Asked for an interval, the peer gave none the node took under the proof ahead it
        // holds of it.
        self.stall_proof_ahead_from(peer);
        match &end {
            IntervalEnd::NothingListed => {
                self.metrics.intervals_declined += 1;
                self.interval_attempts.uncount_empty_listing(now);
            }
            IntervalEnd::NotTaken => self.metrics.intervals_declined += 1,
            IntervalEnd::Fault(_) | IntervalEnd::InvalidAuthorization => {
                self.metrics.intervals_faulted += 1;
            }
        }
        if self.peers.contains_key(&peer) {
            match end {
                IntervalEnd::NothingListed | IntervalEnd::NotTaken => self.decline_interval(peer),
                IntervalEnd::Fault(reason) => self.disconnect(peer, reason, now),
                IntervalEnd::InvalidAuthorization => self.ban(peer, now),
            }
        }
        self.start_deferred_syncs(now);
        // The peer may have disconnected while its proof was being checked.
        self.resume_production(now);
    }

    /// Starts the sync from each peer that holds more work than the node, or announced a
    /// block while an interval synced, and is not being synced from, in the order of the peer
    /// IDs: those whose sync waited for an interval.
    pub(crate) fn start_deferred_syncs(&mut self, now: u64) {
        let head_work = self.chain.head().total_work;
        let mut waiting: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, state)| {
                state.is_handshaken()
                    && (state.claimed_work > head_work || state.announced_during_interval)
                    && !state.is_syncing()
            })
            .map(|(peer, _)| *peer)
            .collect();
        waiting.sort();
        for peer in waiting {
            self.start_sync_with(peer, now);
        }
    }

    /// Forgets the interval being synced from `peer`, which is gone; but not one that waits
    /// for the verdict of a proof. A complete interval needs nothing more of the peer, and one
    /// whose digests' proof is being verified ends with the verdict: until then no other
    /// interval starts, so the syncs of intervals have one proof verified at a time.
    pub(crate) fn forget_interval_sync_peer(&mut self, peer: PeerId, now: u64) {
        if self
            .interval_sync
            .as_ref()
            .is_some_and(|sync| sync.peer == peer && !sync.awaits_verdict())
        {
            self.abandon_interval_sync(now);
        }
    }

    /// Ends a sync whose peer left before the interval was fetched. The syncs that waited for
    /// it start.
    fn abandon_interval_sync(&mut self, now: u64) {
        self.interval_sync = None;
        self.metrics.intervals_abandoned += 1;
        self.start_deferred_syncs(now);
        self.resume_production(now);
    }

    /// On a tick: a peer that let the sync wait past its deadline. One that did not list its
    /// ranges in time declined the interval, with no penalty, and another peer is asked
    /// (design §8.5); one that sent a listing and then stopped serving it is disconnected,
    /// like a peer that owes a reply of the sync by signatures. While the node waits for a
    /// verdict the peer owes nothing.
    pub(crate) fn interval_sync_tick(&mut self, now: u64) {
        let Some(sync) = &self.interval_sync else {
            return;
        };
        if sync.deadline > now || sync.awaits_verdict() {
            return;
        }
        let (peer, stage) = (sync.peer, sync.stage);
        let end = if stage == Stage::Listing {
            IntervalEnd::NotTaken
        } else {
            IntervalEnd::Fault(DisconnectReason::SyncRequestTimedOut)
        };
        self.end_interval_sync(peer, end, now);
    }

    /// The reply to the request for the interval's listing, if `peer` owes one: `true` if
    /// the reply was the sync's.
    pub(crate) fn on_interval_listing(
        &mut self,
        peer: PeerId,
        reply: &ProvenRangesReply,
        now: u64,
    ) -> bool {
        let Some(mut sync) = self.take_interval_sync(peer, Stage::Listing) else {
            return false;
        };
        let result = match reply {
            ProvenRangesReply::Nothing => Err(IntervalEnd::NothingListed),
            ProvenRangesReply::Ranges(listing) => self.take_interval_ranges(
                &mut sync,
                listing.range_ends(),
                Some((listing.format(), listing.proof())),
                now,
            ),
            ProvenRangesReply::WithoutProof(ranges) => {
                self.take_interval_ranges(&mut sync, ranges.as_slice(), None, now)
            }
        };
        self.continue_interval(sync, result, now);
        true
    }

    /// Takes `listed_ranges`, the ranges the peer listed for the interval, with the format
    /// and the proof the listing carries, if any, and asks for what comes next. Under a proof
    /// ahead the node holds of the peer the digests say what the ranges are, so a proof the
    /// listing carries is not looked at. Otherwise that proof is the interval's, and ranges
    /// without one wait for a proof ahead: the node asks for the digests up to the end
    /// of the peer's chain proof.
    fn take_interval_ranges(
        &mut self,
        sync: &mut IntervalSync,
        listed_ranges: &[BlockHash],
        proof: Option<(u8, &ProofBytes)>,
        now: u64,
    ) -> Result<(), IntervalEnd> {
        sync.range_ends = listed_ranges.to_vec();
        if self.proof_ahead_from(sync.peer).is_some() {
            return self.ask_interval_headers_under_proof_ahead(sync, now);
        }
        let Some((format, proof)) = proof else {
            sync.stage = Stage::Digests;
            sync.deadline = interval_reply_deadline(now);
            self.send(sync.peer, Message::GetRangeDigests(sync.after));
            return Ok(());
        };
        let verifier_format = self
            .proof_verifier
            .as_ref()
            .map(|verifier| verifier.format());
        if verifier_format != Some(format) {
            return Err(IntervalEnd::Fault(DisconnectReason::InvalidProvenRanges(
                ExtendProvenChainError::WrongFormat { found: format },
            )));
        }
        sync.proof = Some((format, proof.clone()));
        sync.stage = Stage::Headers;
        self.ask_interval_headers(sync, now);
        Ok(())
    }

    /// The reply to the request for the digests up to the peer's chain proof, if `peer` owes
    /// one to the interval's sync: `true` if the reply was the sync's. The node folds the
    /// digests onto the output its proven chain ends with and asks for the proof to be
    /// verified with the result.
    pub(crate) fn on_interval_digests(
        &mut self,
        peer: PeerId,
        reply: &RangeDigestsReply,
        now: u64,
    ) -> bool {
        let Some(mut sync) = self.take_interval_sync(peer, Stage::Digests) else {
            return false;
        };
        let result = match reply {
            RangeDigestsReply::Nothing => Err(IntervalEnd::NotTaken),
            RangeDigestsReply::Digests(listing) => {
                match self.fold_proof_ahead(peer, sync.after, listing) {
                    Ok(proof_ahead) => {
                        let check = self.ask_for_proof_ahead_verdict(proof_ahead);
                        sync.stage = Stage::DigestsVerdict(check);
                        Ok(())
                    }
                    Err(error) if error.is_the_listing_s_fault() => Err(IntervalEnd::Fault(
                        DisconnectReason::InvalidProvenRanges(error),
                    )),
                    // The node's proven chain moved while the digests came.
                    Err(_) => Err(IntervalEnd::NotTaken),
                }
            }
        };
        self.continue_interval(sync, result, now);
        true
    }

    /// The verdict of the proof ahead named `check`, if the interval's sync waits for it:
    /// `true` if it does. With a proof that verifies the sync goes on to the headers, if the
    /// node kept the proof ahead, and ends if the peer left meanwhile; one that does not
    /// verify is the peer's fault.
    pub(crate) fn on_interval_proof_ahead_verdict(
        &mut self,
        check: ProofCheckId,
        verifies: bool,
        now: u64,
    ) -> bool {
        let Some(mut sync) = self
            .interval_sync
            .take_if(|sync| sync.stage == Stage::DigestsVerdict(check))
        else {
            return false;
        };
        if verifies && !self.peers.contains_key(&sync.peer) {
            // The ranges under the proof were that peer's to give.
            self.abandon_interval_sync(now);
            return true;
        }
        let result = if verifies {
            self.ask_interval_headers_under_proof_ahead(&mut sync, now)
        } else {
            Err(IntervalEnd::Fault(DisconnectReason::InvalidProvenRanges(
                ExtendProvenChainError::ProofRejected,
            )))
        };
        self.continue_interval(sync, result, now);
        true
    }

    /// Goes on to the headers of the ranges the peer listed, taken under the proof ahead the
    /// node holds of it: the first of them, as many as that proof covers. The peer lists up
    /// to the chain proof it holds now, which may end past the one the node verified: it
    /// advanced since. An interval the node holds no proof ahead for, since its
    /// proven chain moved, is not taken.
    fn ask_interval_headers_under_proof_ahead(
        &mut self,
        sync: &mut IntervalSync,
        now: u64,
    ) -> Result<(), IntervalEnd> {
        let proof_ahead = self
            .proof_ahead_from(sync.peer)
            .ok_or(IntervalEnd::NotTaken)?;
        sync.range_ends.truncate(proof_ahead.num_ranges_left());
        sync.stage = Stage::Headers;
        self.ask_interval_headers(sync, now);
        Ok(())
    }

    /// Asks for the headers after the last one held, up to the listing's end.
    fn ask_interval_headers(&mut self, sync: &mut IntervalSync, now: u64) {
        sync.deadline = interval_reply_deadline(now);
        self.send(
            sync.peer,
            Message::GetHeaders(GetHeaders {
                locator: vec![sync.last_hash()],
                stop_hash: sync.end(),
            }),
        );
    }

    /// A `Headers` reply, if `peer` owes the interval's: `true` if the reply was the sync's.
    /// Each header is held to the rules of a synced header (design §3.5 step 1).
    pub(crate) fn on_interval_headers(
        &mut self,
        peer: PeerId,
        headers: &[HeaderWithAuxPow],
        now: u64,
    ) -> bool {
        let Some(mut sync) = self.take_interval_sync(peer, Stage::Headers) else {
            return false;
        };
        let result = self.take_interval_headers(&mut sync, headers, now);
        self.continue_interval(sync, result, now);
        true
    }

    fn take_interval_headers(
        &mut self,
        sync: &mut IntervalSync,
        headers: &[HeaderWithAuxPow],
        now: u64,
    ) -> Result<(), IntervalEnd> {
        let end = sync
            .end()
            .expect("the headers are asked for with a listing");
        if headers.is_empty() {
            // The peer no longer holds the listing's end on its chain.
            return Err(IntervalEnd::NotTaken);
        }
        for HeaderWithAuxPow { header, aux_pow } in headers {
            let parent_hash = sync.last_hash();
            if header.parent_hash != parent_hash {
                return Err(IntervalEnd::Fault(DisconnectReason::HeadersNotLinked));
            }
            let parent = sync
                .views
                .get(&parent_hash)
                .copied()
                .or_else(|| self.block_view(parent_hash))
                .expect("an interval block held, or the block the interval starts after, which the chain index keeps wherever the head is");
            let views = &sync.views;
            let checked = self.check_header(header, aux_pow, &parent, &|hash| {
                views.get(&hash).copied().or_else(|| self.block_view(hash))
            });
            match checked {
                Ok(()) => {}
                Err(HeaderRefusal::Violation(reason)) => return Err(IntervalEnd::Fault(reason)),
                Err(HeaderRefusal::UnknownAncestor) => return Err(IntervalEnd::NotTaken),
            }
            if self.config.is_too_new(header.timestamp, now)
                || sync.blocks.len() == MAX_INTERVAL_BLOCKS
            {
                return Err(IntervalEnd::NotTaken);
            }
            let block_hash = header.hash();
            // When this page came. `commit_interval` holds it to the arrival the parent is
            // stored with, which is not the one staged here for a parent the node holds.
            let arrival = Arrival {
                time_secs: now,
                source: ArrivalSource::Synced,
            };
            let stored = StoredHeader {
                header: *header,
                height: parent.height + 1,
                total_work: parent.total_work.plus(header.difficulty_target.work()),
                status: BlockStatus::Stored,
                arrival,
                // The block is validated when its interval is committed (`commit_interval`).
                validated_secs: None,
            };
            sync.views.insert(block_hash, stored);
            sync.blocks.push(IntervalBlock {
                block_hash,
                stored,
                aux_pow: aux_pow.clone(),
                tx_list: Vec::new(),
            });
            if block_hash == end {
                sync.stage = Stage::TxHashes;
                self.ask_interval_tx_hashes(sync, now);
                return Ok(());
            }
        }
        // A page that is not full is the last the peer has: its chain does not reach the
        // listing's end from here. Only a full page is followed by another, as in the sync by
        // signatures (design §3.5), so a peer cannot pace the node a header at a time.
        if headers.len() < self.config.max_headers_per_reply {
            return Err(IntervalEnd::NotTaken);
        }
        self.ask_interval_headers(sync, now);
        Ok(())
    }

    /// Asks for the transaction hashes of the next blocks that lack them.
    fn ask_interval_tx_hashes(&mut self, sync: &mut IntervalSync, now: u64) {
        sync.tx_hashes_asked = sync.blocks[sync.num_with_tx_hashes..]
            .iter()
            .take(MAX_BLOCKS_PER_TX_HASHES_REQUEST)
            .map(|block| block.block_hash)
            .collect();
        sync.deadline = interval_reply_deadline(now);
        self.send(
            sync.peer,
            Message::GetBlockTxHashes(sync.tx_hashes_asked.clone()),
        );
    }

    /// A `BlockTxHashes` reply, if `peer` owes the interval's: `true` if the reply was the
    /// sync's. Each list is held to its header's commitment and to the rules of an announced
    /// block's list (design §2.5).
    pub(crate) fn on_interval_block_tx_hashes(
        &mut self,
        peer: PeerId,
        reply: &BlockTxHashesReply,
        now: u64,
    ) -> bool {
        let Some(mut sync) = self.take_interval_sync(peer, Stage::TxHashes) else {
            return false;
        };
        let result = self.take_interval_tx_hashes(&mut sync, reply, now);
        // With every transaction already held there is nothing to wait for.
        self.finish_or_continue(sync, result, now, &mut Vec::new());
        true
    }

    fn take_interval_tx_hashes(
        &mut self,
        sync: &mut IntervalSync,
        reply: &BlockTxHashesReply,
        now: u64,
    ) -> Result<(), IntervalEnd> {
        let lists: HashMap<BlockHash, &Vec<TxListEntry>> = reply
            .blocks
            .iter()
            .map(|block| (block.block_hash, &block.tx_list))
            .collect();
        for block_hash in std::mem::take(&mut sync.tx_hashes_asked) {
            let block = &mut sync.blocks[sync.num_with_tx_hashes];
            debug_assert_eq!(block.block_hash, block_hash);
            // The peer no longer holds the block: its chain changed.
            let tx_list = *lists.get(&block_hash).ok_or(IntervalEnd::NotTaken)?;
            if tx_list.len() > self.config.max_txs_per_block {
                return Err(IntervalEnd::Fault(DisconnectReason::TooManyTxs {
                    count: tx_list.len(),
                }));
            }
            if tx_list_root(tx_list) != block.stored.header.tx_list_commitment {
                return Err(IntervalEnd::Fault(DisconnectReason::CommitmentMismatch));
            }
            let mut listed: HashSet<TxHash> = HashSet::new();
            if !tx_list.iter().all(|entry| listed.insert(entry.tx_hash)) {
                return Err(IntervalEnd::Fault(DisconnectReason::DuplicateTxHash));
            }
            // A block past the last range's end belongs to none.
            let range_end = *sync
                .range_ends
                .get(sync.range_index)
                .ok_or(IntervalEnd::NotTaken)?;
            sync.num_txs = count_interval_txs(sync.num_txs, tx_list.len()).map_err(|error| {
                IntervalEnd::Fault(DisconnectReason::InvalidProvenRanges(error))
            })?;
            block.tx_list.clone_from(tx_list);
            sync.num_with_tx_hashes += 1;
            if block_hash == range_end {
                sync.range_index += 1;
            }
        }
        if sync.num_with_tx_hashes < sync.blocks.len() {
            self.ask_interval_tx_hashes(sync, now);
            return Ok(());
        }
        // A range that ends at none of the headers the peer served.
        if sync.range_index < sync.range_ends.len() {
            return Err(IntervalEnd::NotTaken);
        }
        self.sort_interval_transactions(sync);
        sync.stage = Stage::Transactions;
        self.ask_interval_transactions(sync, now);
        Ok(())
    }

    /// Whether a proof of the node's format covers the transaction `entry` lists. A node syncs
    /// an interval only with a verifier.
    fn is_covered(&self, entry: &TxListEntry) -> bool {
        self.proof_verifier.as_deref().is_some_and(|verifier| {
            is_covered(&entry.keys, |scheme| verifier.proves_scheme(scheme))
        })
    }

    /// Sorts the interval's transactions into those the node holds and those it asks for: a
    /// covered one as its body, another whole.
    fn sort_interval_transactions(&self, sync: &mut IntervalSync) {
        for block in &sync.blocks {
            for entry in &block.tx_list {
                let tx_hash = entry.tx_hash;
                if !self.is_covered(entry) {
                    // The node holds one only with a signature it verified, and it is the
                    // block's copy only when signed by the keys the entry names.
                    match self.held_copy(entry) {
                        Some(transaction) => {
                            sync.transactions.insert(entry.clone(), transaction);
                        }
                        None => sync.transactions_to_ask.push_back(entry.clone()),
                    }
                } else {
                    match self.held_body(tx_hash) {
                        Some(body) => {
                            sync.bodies.insert(tx_hash, body);
                        }
                        None => sync.bodies_to_ask.push_back(tx_hash),
                    }
                }
            }
        }
    }

    /// Asks for more of the interval's transactions, up to what the node waits for at once.
    fn ask_interval_transactions(&mut self, sync: &mut IntervalSync, now: u64) {
        while let Some(tx_hashes) = next_request(&mut sync.bodies_to_ask, &mut sync.bodies_awaited)
        {
            self.send(sync.peer, Message::GetBodies(tx_hashes));
        }
        while let Some(entries) = next_request(
            &mut sync.transactions_to_ask,
            &mut sync.transactions_awaited,
        ) {
            self.send(sync.peer, Message::GetListedTxs(entries));
        }
        sync.deadline = interval_reply_deadline(now);
    }

    /// A `Bodies` reply (design §8.7). One the node did not ask `peer` for is ignored. A body
    /// is named by its hash, which is the hash asked for, so a body is what the header
    /// committed to.
    pub(crate) fn on_bodies(&mut self, peer: PeerId, reply: BodiesReply, now: u64) {
        let Some(mut sync) = self.take_interval_sync(peer, Stage::Transactions) else {
            return;
        };
        let mut num_taken = 0;
        for body in reply.bodies {
            let tx_hash = body.tx_hash(self.config.chain_id);
            if sync.bodies_awaited.remove(&tx_hash) {
                sync.bodies.insert(tx_hash, body);
                num_taken += 1;
            }
        }
        if reply
            .not_found
            .iter()
            .any(|tx_hash| sync.bodies_awaited.contains(tx_hash))
        {
            // The peer listed the interval and does not hold a transaction of it.
            self.end_interval_sync(peer, IntervalEnd::NotTaken, now);
            return;
        }
        if num_taken == 0 {
            // A reply that brings no body the node waits for moves nothing, the deadline
            // least of all.
            self.interval_sync = Some(sync);
            return;
        }
        self.ask_interval_transactions(&mut sync, now);
        self.finish_or_continue(sync, Ok(()), now, &mut Vec::new());
    }

    /// A transaction of a `Txs` reply from `peer`, if the interval's sync waits for it:
    /// `true` if it was the sync's. The sync waits for the copy signed by the keys its block's
    /// entry names; a copy of other keys is not its own, and is handled as any copy a peer
    /// sends. Its signature is verified as that of any transaction a peer sends (design §4.4):
    /// an invalid one bans the peer. Writes `restorations` before the interval completes or
    /// the peer is penalized.
    pub(super) fn on_interval_transaction(
        &mut self,
        peer: PeerId,
        transaction: &Transaction,
        now: u64,
        restorations: &mut Vec<WriteOp>,
    ) -> bool {
        let entry = TxListEntry::of_transaction(transaction, self.config.chain_id);
        let Some(mut sync) = self.interval_sync.take_if(|sync| {
            sync.peer == peer
                && sync.stage == Stage::Transactions
                && sync.transactions_awaited.contains(&entry)
        }) else {
            return false;
        };
        let result = if self.check_includable(&transaction.body).is_err() {
            Err(IntervalEnd::Fault(DisconnectReason::NeverIncludableTx))
        } else if !self.authorization_verifies(transaction) {
            self.metrics.invalid_signatures += 1;
            Err(IntervalEnd::InvalidAuthorization)
        } else {
            sync.transactions_awaited.remove(&entry);
            sync.transactions.insert(entry, transaction.clone());
            self.ask_interval_transactions(&mut sync, now);
            Ok(())
        };
        self.finish_or_continue(sync, result, now, restorations);
        true
    }

    /// A transaction `peer` says it does not hold, if the interval's sync waits for it.
    pub(crate) fn on_interval_transaction_not_found(
        &mut self,
        peer: PeerId,
        tx_hash: TxHash,
        now: u64,
    ) {
        if self.interval_sync.as_ref().is_some_and(|sync| {
            sync.peer == peer
                && sync
                    .transactions_awaited
                    .iter()
                    .any(|entry| entry.tx_hash == tx_hash)
        }) {
            self.end_interval_sync(peer, IntervalEnd::NotTaken, now);
        }
    }

    /// Keeps an incomplete interval in flight, or saves earlier signatures before completing
    /// the interval or penalizing the peer.
    fn finish_or_continue(
        &mut self,
        sync: IntervalSync,
        result: Result<(), IntervalEnd>,
        now: u64,
        restorations: &mut Vec<WriteOp>,
    ) {
        if result.is_ok() && (sync.stage != Stage::Transactions || !sync.holds_every_transaction())
        {
            self.interval_sync = Some(sync);
            return;
        }
        self.flush_restorations(restorations);
        match result {
            Ok(()) => self.complete_interval(sync, now),
            Err(end) => self.end_interval_sync(sync.peer, end, now),
        }
    }

    /// Design §8.5 steps 4 to 6, for an interval whose blocks and transactions are all held:
    /// derives it ([`Self::derive_interval`]), and then, for ranges listed with their proof,
    /// folds their digests onto the output the proven chain ends with, asks for the proof to
    /// be verified with the result ([`crate::node::Action::VerifyProof`]) and waits for the
    /// verdict, holding the blocks' writes and the executor that made them. Ranges taken
    /// under the node's proof ahead are checked against its digests, whose proof was verified
    /// before they were fetched, and the interval is committed at once.
    fn complete_interval(&mut self, mut sync: IntervalSync, now: u64) {
        let peer = sync.peer;
        let derived = match self.derive_interval(&sync) {
            Ok(derived) => derived,
            Err(end) => {
                self.end_interval_sync(peer, end, now);
                return;
            }
        };
        let Some((_, proof)) = &sync.proof else {
            let committed = self
                .proof_ahead
                .take_if(|proof_ahead| proof_ahead.peer == peer)
                // The node's proven chain moved while the interval was fetched.
                .ok_or(IntervalEnd::NotTaken)
                .and_then(|proof_ahead| {
                    proof_ahead
                        .matched(&derived.derived_ranges)
                        .map_err(|error| {
                            IntervalEnd::Fault(DisconnectReason::InvalidProvenRanges(error))
                        })
                })
                .and_then(|proof| self.commit_interval(sync, derived, proof, now));
            self.interval_ended(peer, committed, now);
            return;
        };
        let verifier = self
            .proof_verifier
            .as_deref()
            .expect("an interval is derived with the verifier");
        let output = output_after(
            verifier,
            self.output_at_proven_end(verifier),
            derived.derived_ranges.iter().map(|range| range.digest),
        );
        let check = self.ask_for_verdict(proof.clone(), output);
        sync.stage = Stage::Verdict;
        sync.check = Some(IntervalCheck {
            check,
            output,
            derived,
        });
        self.interval_sync = Some(sync);
    }

    /// The verdict of the proof named `check`, if it is the one the interval's sync waits
    /// for: `true` if it was. A proof that verifies commits the interval
    /// ([`Self::commit_interval`]); one that does not is the peer's fault.
    pub(crate) fn on_interval_proof_verdict(
        &mut self,
        check: ProofCheckId,
        verifies: bool,
        now: u64,
    ) -> bool {
        let Some(mut sync) = self.interval_sync.take_if(|sync| {
            sync.check
                .as_ref()
                .is_some_and(|interval_check| interval_check.check == check)
        }) else {
            return false;
        };
        let peer = sync.peer;
        let IntervalCheck {
            check: _,
            output,
            derived,
        } = sync
            .check
            .take()
            .expect("the sync was taken for the check it holds");
        let committed = if verifies {
            let (format, proof) = sync
                .proof
                .take()
                .expect("an interval that waited for the verdict of its proof has the proof");
            let chain_proof = chain_proof_at_end(format, proof, output, &derived.derived_ranges);
            self.commit_interval(sync, derived, RangesProof::AtEnd(chain_proof), now)
        } else {
            Err(IntervalEnd::Fault(DisconnectReason::InvalidProvenRanges(
                ExtendProvenChainError::ProofRejected,
            )))
        };
        self.interval_ended(peer, committed, now);
        true
    }

    /// What follows the sync of an interval from `peer` whose ranges were proven: with it
    /// committed, the next interval from the same peer; otherwise the sync ends as
    /// `committed` says ([`Self::end_interval_sync`]).
    fn interval_ended(&mut self, peer: PeerId, committed: Result<(), IntervalEnd>, now: u64) {
        match committed {
            Ok(()) => {
                self.metrics.intervals_committed += 1;
                // The next interval, from the same peer, while it holds more work or announced
                // a block meanwhile. Then the peers whose sync waited: if an interval started
                // they wait on, and if the peer is synced from by signatures, or not at all,
                // they are asked now.
                let head_work = self.chain.head().total_work;
                if self.peers.get(&peer).is_some_and(|state| {
                    state.claimed_work > head_work || state.announced_during_interval
                }) {
                    self.start_sync_with(peer, now);
                }
                self.start_deferred_syncs(now);
            }
            Err(end) => self.end_interval_sync(peer, end, now),
        }
    }

    /// Design §8.5 steps 4 and 5, for a complete interval: executes the blocks on a copy of
    /// the state in memory, and derives the ranges, with the digest of each, from
    /// the blocks' transaction lists. A block that breaks a rule, whatever the state or on
    /// it, ends the interval before any proof is looked at.
    fn derive_interval(&self, sync: &IntervalSync) -> Result<DerivedInterval, IntervalEnd> {
        let fault = |error| IntervalEnd::Fault(DisconnectReason::InvalidProvenRanges(error));
        // The node's chain moved while the interval was fetched: it no longer starts at the
        // head.
        if self.chain.head().hash != sync.after || self.proven_head().end != sync.after {
            return Err(IntervalEnd::NotTaken);
        }
        let verifier = self
            .proof_verifier
            .as_deref()
            .ok_or(IntervalEnd::NotTaken)?;
        // Design §8.5 step 4: the blocks, executed in memory. Each transaction executes under
        // the keys its block's list names, which the header commits to. The state they reach is
        // kept until the interval is written. Borrow the bodies so
        // the interval holds each only once while it waits for the verdict.
        let mut state = IntervalState::new(&self.storage);
        let mut executor = Executor::new(self.config.account_cache_size);
        let mut block_writes: Vec<Vec<WriteOp>> = Vec::with_capacity(sync.blocks.len());
        let mut block_releases: Vec<Vec<ReleaseListEntry>> = Vec::with_capacity(sync.blocks.len());
        let mut signature_type_totals = SignatureTypeTotals::default();
        for block in &sync.blocks {
            let header = &block.stored.header;
            // A block that breaks a rule is not the peer's fault. Sync by signatures
            // checks the block and marks it invalid.
            if header.gas_used > self.config.block_gas_limit {
                return Err(IntervalEnd::NotTaken);
            }
            let mut signed_bodies = Vec::with_capacity(block.tx_list.len());
            for entry in &block.tx_list {
                let body = if self.is_covered(entry) {
                    sync.bodies
                        .get(&entry.tx_hash)
                        .expect("a complete interval holds the body of every covered transaction")
                } else {
                    if sync.bodies.contains_key(&entry.tx_hash) {
                        // The interval lists this transaction twice, under keys a proof covers
                        // and under others.
                        return Err(IntervalEnd::NotTaken);
                    }
                    &sync
                        .transactions
                        .get(entry)
                        .expect("a complete interval holds every uncovered transaction")
                        .body
                };
                if self.check_includable(body).is_err() {
                    return Err(IntervalEnd::NotTaken);
                }
                signed_bodies.push(SignedBody::from_entry(body, entry));
            }
            // A block that fails on the state, its listed keys included, is not the peer's
            // fault: the header chain holds it. The sync by signatures marks it invalid.
            let applied = executor
                .apply_block(
                    &state,
                    &self.rules,
                    &self.config.execution_params(header.height),
                    self.config.block_gas_limit,
                    header,
                    &signed_bodies,
                )
                .map_err(|_| IntervalEnd::NotTaken)?;
            state.add_block(&applied.writes);
            block_writes.push(applied.writes);
            block_releases.push(applied.releases);
            signature_type_totals.add(&applied.signature_type_totals);
        }
        drop(state);

        // Step 5: the entries and the digests.
        let mut derived_ranges = Vec::with_capacity(sync.range_ends.len());
        let mut range_start = sync.after;
        let mut num_blocks_before = 0;
        for (index, &range_end) in sync.range_ends.iter().enumerate() {
            let num_blocks = 1 + sync.blocks[num_blocks_before..]
                .iter()
                .position(|block| block.block_hash == range_end)
                .expect("every range ends at one of the interval's blocks");
            let range_blocks = num_blocks_before..num_blocks_before + num_blocks;
            let last = &sync.blocks[range_blocks.end - 1];
            let derived = derive_proven_range(
                verifier,
                index,
                range_start,
                (last.block_hash, last.stored.height),
                sync.blocks[range_blocks]
                    .iter()
                    .map(|block| block.tx_list.as_slice()),
            )
            .map_err(fault)?;
            derived_ranges.push(derived);
            range_start = range_end;
            num_blocks_before += num_blocks;
        }
        check_listed_entries(&derived_ranges).map_err(fault)?;
        Ok(DerivedInterval {
            derived_ranges,
            block_writes,
            block_releases,
            signature_type_totals,
            executor,
            num_proven_head_changes: self.num_proven_head_changes(),
        })
    }

    /// Design §8.5 step 6, for an interval whose ranges `proof` covers, which is verified:
    /// in one write stores the blocks, their transactions, the state their execution reached
    /// with each block's undo record, the ranges and, if the proof ends at the
    /// last of them, the proof. The node's head is then the interval's end. If the node's
    /// chain or proven chain moved since the interval was executed, nothing is written.
    fn commit_interval(
        &mut self,
        mut sync: IntervalSync,
        derived: DerivedInterval,
        proof: RangesProof,
        now: u64,
    ) -> Result<(), IntervalEnd> {
        let DerivedInterval {
            derived_ranges,
            block_writes,
            block_releases,
            signature_type_totals,
            executor,
            num_proven_head_changes,
        } = derived;
        let previous_head = self.chain.head();
        // The node's chain moved while the proof was verified: the interval no longer starts
        // at the head, or was folded onto a proven chain that changed since.
        if previous_head.hash != sync.after
            || self.proven_head().end != sync.after
            || self.num_proven_head_changes() != num_proven_head_changes
        {
            return Err(IntervalEnd::NotTaken);
        }

        let (chain_proof, proof_ahead) = proof.into_parts();

        let mut ops = Vec::new();
        let mut touched = Vec::new();
        let mut num_txs = 0;
        let mut parent_arrival = self
            .chain
            .get(sync.after)
            .expect("the interval starts after the head")
            .arrival;
        for (block, writes) in sync.blocks.iter_mut().zip(block_writes) {
            // A header the node held before, or was sent while the interval waited, keeps the
            // arrival it was stored with: an arrival is set once. One above it is no earlier.
            block.stored.arrival = match self.chain.get(block.block_hash) {
                Some(held) => held.arrival,
                None => Arrival::after(
                    parent_arrival,
                    ArrivalSource::Synced,
                    block.stored.arrival.time_secs,
                ),
            };
            parent_arrival = block.stored.arrival;
            // The interval's blocks are held whole and valid from here, not from when their
            // headers came.
            block.stored.validated_secs = Some(block.stored.arrival.validated_secs(now));
            // Each proven entry names the block its range starts after.
            let range_index =
                derived_ranges.partition_point(|range| range.last_height < block.stored.height);
            let range_start = derived_ranges
                .get(range_index)
                .expect("every block of the interval is in one of its ranges")
                .after;
            let mut transactions = Vec::with_capacity(block.tx_list.len());
            for entry in &block.tx_list {
                let tx_hash = entry.tx_hash;
                let transaction = if !self.is_covered(entry) {
                    // No mark is ever written for an entry that a proof does not cover, so the
                    // node holds this one with signatures or not at all.
                    BlockTx::Signed {
                        tx_hash,
                        transaction: sync.transactions.remove(entry).expect(
                            "execution checks nonces, so each verified uncovered entry occurs once",
                        ),
                    }
                } else if let Some(copy) = self.in_memory_copy(entry) {
                    BlockTx::Signed {
                        tx_hash,
                        transaction: copy.clone(),
                    }
                } else {
                    BlockTx::Proven {
                        entry: entry.clone(),
                        body: sync.bodies.remove(&tx_hash).expect(
                            "execution checks nonces, so each covered transaction occurs once",
                        ),
                        after: range_start,
                    }
                };
                transactions.push(transaction);
            }
            ops.push(WriteOp::PutBlock {
                block_hash: block.block_hash,
                stored: block.stored,
                aux_pow: Some(Box::new(block.aux_pow.clone())),
                transactions,
            });
            touched.extend(writes.iter().filter_map(|write| match write {
                WriteOp::PutStateRow(row) => touched_address(row),
                _ => None,
            }));
            ops.extend(writes);
            ops.push(WriteOp::ConnectHead {
                head: ChainHead {
                    hash: block.block_hash,
                    height: block.stored.height,
                    total_work: block.stored.total_work,
                },
            });
            num_txs += block.tx_list.len();
        }
        let (proven_writes, proven_head) = proven_chain_writes(derived_ranges, chain_proof);
        ops.extend(proven_writes);
        self.storage.write(ops);

        for (block, releases) in sync.blocks.iter().zip(&block_releases) {
            for entry in &block.tx_list {
                self.remove_included(entry);
            }
            self.insert_header(block.block_hash, block.stored);
            self.chain.connect(block.block_hash);
            self.metrics.count_releases(releases);
        }
        // The state after the interval is the one the copy reached: its cache of account
        // records is the node's from here.
        self.executor = executor;
        self.touched.extend(touched);
        self.proven_chain_extended(proven_head, proof_ahead);
        self.metrics.blocks_connected += count_of(sync.blocks.len());
        self.metrics.txs_connected += count_of(num_txs);
        self.metrics
            .connected_by_signature_type
            .add(&signature_type_totals);
        self.head_changed(previous_head, true, now);
        Ok(())
    }
}

/// The items of the next request, hashes or entries, moved from `to_ask` to `awaited`: as many
/// as one request names and the node waits for at once. `None` when nothing is left to ask for, or the node
/// already waits for [`MAX_TX_HASHES_AWAITED`].
fn next_request<T: Clone + Eq + Hash>(
    to_ask: &mut VecDeque<T>,
    awaited: &mut HashSet<T>,
) -> Option<Vec<T>> {
    if to_ask.is_empty() || awaited.len() >= MAX_TX_HASHES_AWAITED {
        return None;
    }
    let num_asked = to_ask
        .len()
        .min(MAX_TX_HASHES_PER_REQUEST)
        .min(MAX_TX_HASHES_AWAITED - awaited.len());
    let asked: Vec<T> = to_ask.drain(..num_asked).collect();
    awaited.extend(asked.iter().cloned());
    Some(asked)
}

/// When a reply of an interval's sync asked for at `now` is due. A local deadline, which
/// decides no block and no state: saturating at `u64::MAX` only makes it never come.
const fn interval_reply_deadline(now: u64) -> u64 {
    now.saturating_add(INTERVAL_REPLY_TIMEOUT_SECS)
}

#[cfg(test)]
#[path = "interval_sync_test.rs"]
mod interval_sync_test;
