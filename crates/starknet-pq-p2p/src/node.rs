//! The node: what it does with each message (design §2, §4), the storage events (§5.3), header
//! sync (§3) and block production (§6), as a state machine without I/O.
//!
//! The transport feeds [`Node`] events and carries out the [`Action`]s it emits. Time is passed
//! in as seconds since the Unix epoch, so the machine is deterministic and testable.
//!
//! This file holds the node's types, its entry points and its peers. The rest of `impl Node` is
//! split by what it handles: `tx_relay` and `tx_admission` for transactions, `block_relay`,
//! `fork_choice` and `header_sync` for blocks, `production` for templates and candidates,
//! `fast_sync` and `interval_sync` for proven ranges, and `depth_pruning` for what the node
//! deletes behind its head.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use starknet_pq_discovery::PeerAddress;
use starknet_pq_ledger_core::{
    AccountPolicy, CancelCount, Delay, MAX_BLOCK_TIMESTAMP, PendingPolicyChange, PolicyRef,
    PreparationError, SignerError, WatcherRows, WatcherState,
};
use tracing::{error, warn};

use crate::block::BlockHeader;
use crate::candidate_book::{Candidate, CandidateBook};
use crate::chain::{ChainIndex, ChainRecoveryError};
use crate::config::NodeConfig;
use crate::duration_counts::DurationCounts;
use crate::executor::Executor;
use crate::finality::{Finality, FinalityState};
use crate::hash::{Address, AuthorizationDigest, BlockHash, Digest, TxHash};
use crate::message::{
    Channel, Handshake, MAX_TX_HASHES_PER_ANNOUNCE, MAX_TX_HASHES_PER_REQUEST, Message,
};
use crate::peer::{ConnectionKind, Direction, InFlightRequests, Peer, PeerCounts, ReplyKind};
use crate::peer_score::{
    DISCONNECT_POINTS, INVALID_DATA_POINTS, MINOR_FAULT_POINTS, PeerScores, REFUSAL_SCORE, halved,
};
use crate::pending::{BlockOrigin, PendingBlocks};
use crate::pool::TxPool;
use crate::producer::SharedTemplate;
use crate::proof_check::ProofCheckId;
use crate::pruning::PruneMetrics;
use crate::recent::RecentSet;
use crate::refusal_counts::RefusalCounts;
use crate::release_outcome::{ReleaseEffect, ReleaseListEntry};
use crate::rules::ConsensusRules;
use crate::signature_type::SignatureTypeTotals;
use crate::storage::{AccountRecord, ChainHead, StateRow, Storage, StoredHeader, WriteOp};
use crate::transaction::{Amount, Nonce, Transaction};
use crate::transfer_status::{self, DelayedStatus, DelayedStatusError};
use crate::tx_execution::TxFailure;
use crate::tx_list_entry::TxListEntry;
use crate::units::{ChainId, ConnectionNonce, Height, PeerId, ProtocolVersion};
use crate::upgrades::UpgradeId;
use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_pow::aux_pow::AuxPowError;
use starknet_pq_pow::submitted_aux_pow::SubmittedAuxPowError;
use starknet_pq_pow::work::Work;

mod block_relay;
mod depth_pruning;
mod fork_choice;
mod header_sync;
mod production;
mod tx_admission;
mod tx_relay;

#[path = "fast_sync.rs"]
pub(crate) mod fast_sync;
#[path = "interval_sync.rs"]
mod interval_sync;

use fork_choice::FINALITY_HALTED;
pub use interval_sync::MAX_INTERVAL_BLOCKS;
use interval_sync::{IntervalAttempts, IntervalSync};
pub use tx_admission::AdmissionRules;

pub use fast_sync::{
    ExtendProvenChainError, PROOF_REQUEST_TIMEOUT_SECS, PROVEN_RANGES_ASK_INTERVAL_SECS,
    ProvenEndProof, ProvenHead,
};
use fast_sync::{
    Extension, ListingOrigin, ProofAhead, ProofAheadCheck, ProvenChainPart, ProvenRangesRequest,
    count_of,
};

/// How many blocks the node remembers it announced (`Node::announced`).
const ANNOUNCED_RETENTION: usize = 64;
/// How many branches refused for what the node pruned it remembers as logged.
const REFUSED_BRANCHES_REMEMBERED: usize = 16;

/// The block that includes a transaction on the current chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxInclusion {
    pub block_hash: BlockHash,
    pub height: Height,
    /// Zero-based position in the block's transaction list.
    pub position: u32,
}

/// An account's policy as the node shows it at its head ([`Node::account_policy_state`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyStateAtHead {
    /// `None` means the initial policy applies and the signing key derives the address.
    pub active: Option<AccountPolicy>,
    /// Pending proposal and expected activation time in Unix seconds at this head.
    pub pending: Option<(PendingPolicyChange, u64)>,
    /// When history is read, all watchers of this account's authorizing policy in order,
    /// including idle ones. Otherwise empty. Read the guardian's own policy state separately.
    pub history_watchers: Vec<Address>,
    /// Alerts this account has issued as a watcher.
    pub watcher: WatcherState,
    /// Current levels in active policy order, zero for idle watchers and absent unless requested.
    pub watcher_alert_levels: Option<Vec<Delay>>,
}

/// Why the node closed a connection (design §4.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    WrongNetwork {
        theirs: ChainId,
    },
    /// The peer's version is older than the upgrade in force at the next block needs.
    OutdatedPeer {
        theirs: ProtocolVersion,
    },
    /// A header without the ID of the upgrade in force at its height: the peer follows other
    /// rules from an upgrade on (design item 38).
    WrongUpgradeId {
        theirs: UpgradeId,
    },
    MessageBeforeHandshake,
    DuplicateHandshake,
    /// No `Handshake` within `request_timeout_secs` of the connection (design §2.1).
    HandshakeTimedOut,
    /// The `Handshake` carries a number the node sent on a connection it opened: the node
    /// reached itself (design §2.1).
    SelfConnection,
    /// The peer's IP is banned.
    Banned,
    /// A transaction whose authorization does not verify.
    InvalidAuthorization,
    /// The minor faults of this connection reached the refusal score.
    RepeatedMinorFaults,
    /// A frame that is too long or does not decode.
    MalformedMessage,
    /// The peer does not read what is queued to it.
    SendQueueStalled,
    /// A header failing its target.
    InvalidProofOfWork,
    /// A header carrying a target other than the one the difficulty rule prescribes.
    WrongTarget,
    /// A header whose height is not its parent's plus one.
    WrongHeight,
    /// A header whose timestamp is not after its parent's.
    TimestampNotAfterParent,
    /// A header whose timestamp is above `MAX_BLOCK_TIMESTAMP`.
    TimestampPastBound,
    /// The announced transaction list does not match the header's commitment.
    CommitmentMismatch,
    /// A transaction hash twice in a block's list.
    DuplicateTxHash,
    /// More transactions than `max_txs_per_block`.
    TooManyTxs {
        count: usize,
    },
    /// The transaction fails a stateless admission rule (design §4.4 step 2).
    NeverIncludableTx,
    /// No locator entry on our chain, genesis included: another network (design §3.3).
    UnknownLocator,
    /// No `Headers` or `BlockTxHashes` reply within `request_timeout_secs` of the request
    /// (design §3.7).
    SyncRequestTimedOut,
    /// A `ProvenRanges` or `RangeDigests` reply the node asked for that does not hold: its
    /// ranges, digests or proof are not those of the node's own blocks (design §8.5
    /// step 6).
    InvalidProvenRanges(ExtendProvenChainError),
    /// A `Headers` reply whose first header has an unknown parent or whose headers do not
    /// chain (design §3.5 step 1).
    HeadersNotLinked,
    /// The peer's header chain ended with less work than its `Handshake` claimed (design
    /// §3.8, testnet candidate).
    WorkClaimUnmet {
        claimed: Work,
        best: Work,
    },
}

impl DisconnectReason {
    /// The bad points the disconnect adds to the peer's address (design §4.8).
    pub const fn points(self) -> u8 {
        match self {
            // Each minor fault added its own point.
            Self::Banned | Self::RepeatedMinorFaults => 0,
            // The node reached itself: the address is its own, and no peer is at fault.
            Self::SelfConnection => 0,
            // Points would also refuse the up-to-date nodes of its address.
            Self::OutdatedPeer { .. } => 0,
            Self::SyncRequestTimedOut
            | Self::HandshakeTimedOut
            | Self::SendQueueStalled
            | Self::WrongNetwork { .. }
            | Self::WrongUpgradeId { .. }
            | Self::UnknownLocator => DISCONNECT_POINTS,
            Self::MalformedMessage
            | Self::InvalidAuthorization
            | Self::MessageBeforeHandshake
            | Self::DuplicateHandshake
            | Self::InvalidProofOfWork
            | Self::WrongTarget
            | Self::WrongHeight
            | Self::TimestampNotAfterParent
            | Self::TimestampPastBound
            | Self::CommitmentMismatch
            | Self::DuplicateTxHash
            | Self::TooManyTxs { .. }
            | Self::NeverIncludableTx
            | Self::InvalidProvenRanges(_)
            | Self::HeadersNotLinked
            | Self::WorkClaimUnmet { .. } => INVALID_DATA_POINTS,
        }
    }
}

/// What the transport must do (design §2: what a node sends; §4.8: penalties).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Send {
        peer: PeerId,
        message: Message,
    },
    /// Close the connection; the node forgot the peer already.
    Disconnect {
        peer: PeerId,
        reason: DisconnectReason,
    },
    /// After a fault of `peer`, new connections with `ip` are refused before `until` (seconds
    /// since the Unix epoch, exclusive): the transport asks [`Node::is_banned`] before each.
    /// Connections already up stay: one at fault has its own [`Action::Disconnect`].
    Ban {
        peer: PeerId,
        ip: IpAddr,
        until: u64,
    },
    HeadChanged(ChainHead),
    /// Call [`Node::delayed_tx_requests_due`] with `batch` once `delay_millis` have passed.
    /// The node's clock counts whole seconds, so the transport keeps this time.
    DelayTxRequests {
        batch: u64,
        delay_millis: u64,
    },
    /// Find out whether `proof` verifies with the public output `output`, under the node's
    /// verifier ([`Node::proof_verifier`]), and tell the node ([`Node::on_proof_verdict`]).
    /// Verifying is the one step of taking a listing that reads nothing of the node, and the
    /// slowest, so the node does not do it while it handles an event (design §8.5).
    VerifyProof {
        check: ProofCheckId,
        proof: ProofBytes,
        output: ProofOutput,
    },
}

/// Counters the design asks for or that tests read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeMetrics {
    /// Signatures checked, whether or not they verified: the work of verifying.
    pub signatures_verified: u64,
    /// Offered transactions whose authorization was judged invalid, whether a peer sent them
    /// or the node's own user submitted them.
    pub invalid_signatures: u64,
    /// Blocks that failed stateless validation.
    pub invalid_blocks: u64,
    /// Blocks that failed state validation, descendants not counted.
    pub state_invalid_blocks: u64,
    pub txs_pooled: u64,
    /// Transactions the pool refused, by reason.
    pub txs_refused: RefusalCounts,
    /// Pool transactions dropped because they failed in a block the node worked out for a
    /// template (`ACCOUNT_TX_DESIGN.md`, 4.5). One that only did not fit the block's gas is
    /// not counted: it stays in the pool.
    pub txs_dropped_in_template: u64,
    /// Head changes that disconnected at least one block.
    pub reorgs: u64,
    /// Blocks that passed state validation and joined the current chain, a block again each
    /// time it joins.
    pub blocks_connected: u64,
    /// Blocks reverted off the current chain.
    pub blocks_disconnected: u64,
    /// Transactions of the blocks counted in `blocks_connected`.
    pub txs_connected: u64,
    /// The transactions, gas and fees of the blocks counted in `blocks_connected`, by what
    /// signed them. What a reorg reverts is not taken off.
    pub connected_by_signature_type: SignatureTypeTotals,
    /// Transactions of the blocks counted in `blocks_disconnected`.
    pub txs_disconnected: u64,
    /// Bytes of the transactions in the pool, as encoded: a level, not a count.
    pub pool_bytes: u64,
    /// Bytes of the transactions held for pending blocks alone, as encoded: a level, not a
    /// count.
    pub held_bytes: u64,
    /// Times fork choice looked at every stored block. It does so only at
    /// startup: once to begin with, and once more for each block that fails state
    /// validation in it.
    pub stored_block_scans: u64,
    /// Delayed transfers released by the blocks counted in `blocks_connected`.
    pub releases_released: u64,
    /// Delayed transfers those blocks moved to a later release time.
    pub releases_rescheduled: u64,
    /// Delayed transfers those blocks dropped because a policy change of the sender canceled
    /// them.
    pub releases_dropped_canceled: u64,
    /// Delayed transfers those blocks dropped because the sender's balance did not cover the
    /// amounts.
    pub releases_dropped_insufficient_funds: u64,
    /// Intervals synced from proofs and written (design §8.5). Each sync of an interval the
    /// node starts is counted once, in this or one of the three counters below.
    pub intervals_committed: u64,
    /// Interval syncs that ended without the interval and by no fault of their peer: it
    /// listed nothing, not in time, or an interval the node does not take (design §8.5,
    /// "Another peer before signatures").
    pub intervals_declined: u64,
    /// Interval syncs that ended with a fault of their peer: one that is still connected is
    /// disconnected (design §8.5).
    pub intervals_faulted: u64,
    /// Interval syncs dropped because their peer left before the interval was fetched.
    pub intervals_abandoned: u64,
    /// What the node pruned by depth.
    pub prune: PruneMetrics,
    /// How long each connection of a block to the current chain took, its execution and its
    /// write.
    pub block_connect_durations: DurationCounts,
    /// How long each tick took, whatever it did.
    pub tick_durations: DurationCounts,
}

impl NodeMetrics {
    /// A block joined the current chain with `releases`: their outcomes are counted.
    fn count_releases(&mut self, releases: &[ReleaseListEntry]) {
        for release in releases {
            // Metrics: a count of outcomes, which decides nothing.
            let counter = match release.effect {
                ReleaseEffect::Released => &mut self.releases_released,
                ReleaseEffect::Rescheduled { .. } => &mut self.releases_rescheduled,
                ReleaseEffect::DroppedCanceled => &mut self.releases_dropped_canceled,
                ReleaseEffect::DroppedInsufficientFunds => {
                    &mut self.releases_dropped_insufficient_funds
                }
            };
            *counter += 1;
        }
    }
}

/// Why the local pool refused a transaction (design §4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The account has already used this nonce.
    NonceTooLow {
        /// The account's next nonce at the head used for admission.
        expected_nonce: Nonce,
    },
    /// The pool holds one transaction per sender at the account's next nonce.
    /// A wallet waits for inclusion before submitting the following nonce.
    NonceTooHigh {
        /// The account's next nonce at the head used for admission.
        expected_nonce: Nonce,
    },
    InsufficientFunds,
    /// The transaction cannot fit under the pool limits.
    PoolFull,
    /// The price increase is attainable but the bid falls short.
    ReplacementUnderpriced {
        /// The hash of the transaction in the sender's pool slot at refusal.
        pool_tx_hash: TxHash,
    },
    /// The action ranks lower or the required price exceeds the applicable maximum.
    ReplacementNotAllowed {
        /// The hash of the transaction in the sender's pool slot at refusal.
        pool_tx_hash: TxHash,
    },
    /// Execution rejected the offer at the current head. A different policy or balance
    /// can change the result.
    RuleNotMet(TxFailure),
}

impl Refusal {
    /// Whether the same body could be admitted if other keys signed it.
    fn is_for_signing_keys(&self) -> bool {
        let Self::RuleNotMet(TxFailure::Preparation(PreparationError::Signers(error))) = self
        else {
            return false;
        };
        match error {
            SignerError::SenderCount { .. }
            | SignerError::GuardianCount { .. }
            | SignerError::UnauthorizedKey(_)
            | SignerError::WrongScheme(_)
            | SignerError::RepeatedKey(_) => true,
            // The body and the policies in force decide these, whoever signs.
            SignerError::MissingTriplet { .. }
            | SignerError::WatcherDisabled
            | SignerError::WrongGuardian
            | SignerError::GuardianDisabled => false,
        }
    }
}

/// Which verified copy the node is placing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopySource {
    Offered,
    /// A held copy gives way to another offer on a rule refusal, without counting it.
    Held,
    /// The same body with a new authorization in place of a stale local one.
    Reauthorized,
}

/// What became of a transaction handed to the node locally ([`Node::submit_transaction`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Pool,
    Refused(Refusal),
    /// Already in a block of the current chain.
    AlreadyIncluded,
    /// The authorization is not valid under the sender's policy: the key is not the
    /// account's, or the signature does not verify.
    InvalidSignature,
    /// No block can ever include it (design §4.4 step 2).
    NeverIncludable(TxFailure),
}

impl From<Result<(), Refusal>> for SubmitOutcome {
    fn from(result: Result<(), Refusal>) -> Self {
        match result {
            Ok(()) => Self::Pool,
            Err(reason) => Self::Refused(reason),
        }
    }
}

/// Why a transaction offered to the node went no further than the checks before placement
/// (design §4.4 steps 2 to 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotAdmitted {
    /// No block can ever include it (step 2).
    NeverIncludable(TxFailure),
    /// It fails a check on the head's state or misses the replacement margin (step 4).
    Refused(Refusal),
    /// Its authorization is not valid (step 5).
    InvalidSignature,
}

/// Why a candidate's block whose AuxPoW passed its check was not stored as the head
/// (`Node::store_own_block`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotStored {
    /// A transaction of the candidate is no longer held anywhere.
    TransactionGone,
    /// The block did not join the chain: its state validation failed.
    NotConnected,
}

/// Why a proof of work submitted for a candidate of a reward address made no block
/// ([`Node::submit_aux_proof`], design §6.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxProofRefusal {
    /// Production waits for a sync (design §3.7): the node takes no proof until it produces
    /// again.
    Syncing,
    /// The hash is of no candidate this producer holds on the current head: it never made
    /// one, forgot it at the cap, or dropped it when the head changed.
    UnknownCandidate,
    /// The bytes are not one proof in the serialization pool software sends.
    Undecodable(SubmittedAuxPowError),
    /// The proof fails the AuxPoW check of design §6.1 for the candidate, or its transaction is
    /// no coinbase an AuxPoW holds ([`AuxPowError::NotACoinbase`]).
    ProofFails(AuxPowError),
    /// A transaction needed to store the candidate's block is unavailable.
    TransactionGone,
    /// The proof passes, and the block did not join the chain: its state validation failed,
    /// which a template built from the pool rules out.
    NotConnected,
}

/// The block candidate of a reward address ([`Node::request_candidate`]): what the caller mines,
/// and what it is told about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressCandidate {
    /// The hash of `header`: what a proof of work for the candidate commits to.
    pub block_hash: BlockHash,
    /// The candidate's header: its parent is the head, its reward address the caller's.
    pub header: BlockHeader,
    /// The height of the candidate's block.
    pub height: Height,
    /// What the block credits the reward address when it is applied (design §6.4): the block
    /// reward and the fees of its transactions.
    pub credit: Amount,
    /// The hash of the oldest candidate remembered, which this call made the node forget: the
    /// cap on remembered candidates was reached, which no honest use does, so the caller logs
    /// a warning. `None` if nothing was forgotten.
    pub forgotten: Option<BlockHash>,
}

impl AddressCandidate {
    /// Compute the credit before changing the candidate book (design §6.4).
    fn new(candidate: &Candidate, rules: &impl ConsensusRules) -> Result<Self, CandidateRefusal> {
        let credit = candidate
            .template()
            .content
            .fees
            .checked_add(rules.block_reward(candidate.header()))
            .ok_or(CandidateRefusal::IncomeOverflows)?;
        Ok(Self {
            block_hash: candidate.block_hash(),
            header: *candidate.header(),
            height: candidate.template().height,
            credit,
            forgotten: None,
        })
    }
}

/// Why a reward address gets no candidate ([`Node::request_candidate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateRefusal {
    /// The node has no block to offer: it is not a producer, production waits for a sync
    /// (design §3.7), or it is stopped, as while a block on the head would be stamped further
    /// ahead of the clock than nodes accept.
    NoTemplate,
    /// The block reward and the fees of the template's transactions pass
    /// `u128::MAX` together: applying a block of the template would fail (design §4.2).
    IncomeOverflows,
}

/// Why a header does not pass the checks that need its parent ([`Node::check_header`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderRefusal {
    /// A protocol violation: the reason to disconnect the peer that sent the header.
    Violation(DisconnectReason),
    /// The difficulty rule reads an ancestor of the header that this node holds neither stored
    /// nor pending, so the target the header must carry is unknown. Not a fault of the peer's:
    /// the node forgot the ancestor.
    UnknownAncestor,
}

/// The outcome of handling a block (an announcement or a synced header with its
/// transaction list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockOutcome {
    /// Already stored, pending or known invalid.
    Known,
    /// The parent, or an ancestor the difficulty rule reads, is neither stored nor pending.
    UnknownParent,
    /// Failed a check; the peer was disconnected if the check was a protocol violation.
    Rejected,
    /// Stamped too far ahead of the local clock. Not a fault of the block or of the peer: the
    /// block is dropped unmarked, and is accepted when it comes again after its time.
    TooNew,
    /// A synced block that the peer's pending cap has no room for.
    PendingCapReached,
    /// Its chain leaves the last final block (design §3.8): dropped, and no fault of the
    /// peer's.
    BelowHeaderFloor,
    /// Pending or stored.
    Accepted,
}

/// A block fails one of the stateless rules that read its transactions (design §4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockRuleFailure {
    GasAboveLimit,
    InvalidBody,
    MissingTx,
}

/// Where a transaction offered to the pool comes from.
#[derive(Clone, Copy, Debug)]
struct Offer {
    /// The peer it came from, which is not announced to.
    from: Option<PeerId>,
    /// Whether peers are told if it enters the pool. Not for a transaction that a reorg
    /// returns from a reverted block or one that was in the pool already. A transaction held
    /// with a reverted block that a peer announces is told like a new one (design §5.3 E10).
    announce: bool,
    /// The pool entry's `first_seen` time in Unix seconds.
    seen: u64,
}

/// How many of the blocks it stored from proofs handed in to it a node remembers as its own
/// ([`Node::is_own_block`]). A local bound on a figure: past it the oldest is forgotten, and a
/// reorg back to it counts it as another node's.
pub const OWN_BLOCKS_REMEMBERED: usize = 1_024;

/// How many block intervals a node goes on producing after its last mining call (design §6.5):
/// then it builds no more templates until a pool calls again, as Bitcoin Core builds one only
/// for a caller.
pub const IDLE_PRODUCTION_INTERVALS: u64 = 10;

/// How many block intervals behind the clock the head may be stamped for the node to count as
/// caught up with the network (design §3.7): as many as Bitcoin's 24 hours hold.
pub const RECENT_HEAD_INTERVALS: u64 = 144;

/// The production of a node a pool has called within [`IDLE_PRODUCTION_INTERVALS`] block
/// intervals ([`Node::request_template`]); a node nobody calls has none.
#[derive(Debug)]
struct ProducerState {
    /// Unix time in seconds of the last mining call: a template or candidate asked for, or a
    /// proof of work handed in.
    last_mining_call: u64,
    /// The template mining calls are answered from: its candidates differ only in the reward
    /// address the caller names. `None` while production is paused.
    template: Option<Arc<SharedTemplate>>,
    /// Shared contents of the last template, retained during pauses.
    last_shared: Option<Arc<SharedTemplate>>,
    /// When the template was last built or withdrawn, in Unix seconds.
    last_rebuild: u64,
    /// The candidates made for reward addresses on the current head ([`Node::request_candidate`]),
    /// each derived from a template on that head.
    candidates: CandidateBook,
    /// Signed copies retained after pool removal for outstanding mining candidates.
    candidate_txs: HashMap<TxListEntry, Transaction>,
}

impl ProducerState {
    /// Forgets the transactions of `candidate_txs` that no remembered candidate lists: after
    /// the book forgot a candidate, for its cap or with all the others.
    fn forget_unlisted_candidate_txs(&mut self) {
        if self.candidate_txs.is_empty() {
            return;
        }
        let listed = self.candidates.listed_entries();
        self.candidate_txs.retain(|entry, _| listed.contains(entry));
    }

    /// Shared contents of the current template, absent while production is stopped.
    fn shared_template(&self) -> Option<&Arc<SharedTemplate>> {
        self.template.as_ref()
    }
}

/// The node state machine. `S` is the storage, `R` holds the consensus rules the protocol
/// defers to.
pub struct Node<S, R> {
    config: NodeConfig,
    storage: S,
    rules: R,
    chain: ChainIndex,
    /// The finality windows (design §4.10); `None` on a node configured to run none.
    finality: Option<Finality>,
    /// The first blocks of the last [`REFUSED_BRANCHES_REMEMBERED`] branches refused for what
    /// the node pruned, each logged once while it is among them.
    refused_branches: RecentSet<BlockHash>,
    executor: Executor,
    pool: TxPool,
    pending: PendingBlocks,
    /// Exact copies that passed cryptographic checks. Account rules still apply.
    valid_signatures: RecentSet<(TxHash, AuthorizationDigest)>,
    /// Keep failures separately so normal traffic cannot evict them.
    invalid_signatures: RecentSet<(TxHash, AuthorizationDigest)>,
    /// Blocks announced to at least one peer, so that a head reached by sync is announced once
    /// the node is caught up (design §3.6) and never twice.
    announced: RecentSet<BlockHash>,
    in_flight: InFlightRequests,
    /// Transactions inbound peers announced that the node may not ask them for yet, with
    /// those announcers, first announcer first (design §2.2 step 3).
    delayed_requests: HashMap<TxHash, Vec<PeerId>>,
    /// The transactions of `delayed_requests` by the [`Action::DelayTxRequests`] that ends
    /// their delay. Each is in one batch.
    delayed_batches: HashMap<u64, Vec<TxHash>>,
    next_delayed_batch: u64,
    peers: HashMap<PeerId, Peer>,
    /// Bad points per IP (design §5.1, `peer_scores`).
    scores: PeerScores,
    /// Transactions of blocks disconnected since the last head change (design §5.2).
    returning: Vec<TxListEntry>,
    /// Accounts changed by blocks applied or reverted since the last head change (design §5.2).
    touched: BTreeSet<Address>,
    /// Whether a block was undone since the last head change: the gas of any pool transaction
    /// may have risen, so the whole pool is checked again (design §5.3 E6).
    undone_since_head_change: bool,
    /// The local submissions for all pool peers, exact retries included, to announce once more
    /// at the next head change: a peer that was a block behind may have refused them (design
    /// §5.3 E6). One that leaves the pool leaves this set too, unless a block included it: a
    /// failed switch returns that one to the pool.
    submitted_since_head_change: BTreeSet<TxHash>,
    producer: Option<ProducerState>,
    /// The blocks this node stored from proofs handed in to it since it started, the last
    /// [`OWN_BLOCKS_REMEMBERED`] of them.
    own_blocks: RecentSet<BlockHash>,
    /// Startup fork choice sets this before `Node::new` returns. Each subsequent fork
    /// choice preserves the best stored head invariant (design §4.5 step 10).
    head_is_best_stored_block: bool,
    metrics: NodeMetrics,
    actions: Vec<Action>,
    /// For each peer, the index in `actions` of the last message queued to its control
    /// connection since the actions were last drained: an announcement or a request of
    /// transactions joins it when it is of the same kind ([`Self::send`]).
    last_control_send: HashMap<PeerId, usize>,
    /// The verifier of the network's proof format (design §8.8); `None` for a node that was
    /// given none, which accepts no proof.
    proof_verifier: Option<Arc<dyn ProofVerifier + Send + Sync>>,
    /// Where the node's proven chain ends (design §8.4).
    proven_head: ProvenHead,
    /// How many times `proven_head` was set since the node started. What the node derived of
    /// a listing while this had one value holds only while it still has it: the listing was
    /// folded onto the proven chain as it was then.
    num_proven_head_changes: u64,
    /// How many proofs the node asked to have verified since it started: the next one's name.
    num_proof_checks: u64,
    /// The listings over blocks the node holds whose proofs are being verified, each with
    /// who gave it (design §8.5): at most one from a peer, since the node asks for no ranges
    /// while one waits here.
    extensions_awaiting_verdict: HashMap<ProofCheckId, (Extension, ListingOrigin)>,
    /// The verified proof of a peer that ends past the node's proven chain, under which the
    /// node extends that chain by the peer's ranges (design §8.5). Gone when the proven chain
    /// changes in any other way, when the peer leaves, when its ranges are not those of its
    /// digests, and when another peer's verified proof takes its place. Kept, and marked as
    /// stalled, when the peer, asked for ranges, gives none the node takes under it.
    proof_ahead: Option<ProofAhead>,
    /// The proofs ahead whose proofs are being verified (design §8.5): at most one the node
    /// asked a peer for over blocks it holds, since it asks for none while one waits here,
    /// and one per interval a peer listed, of which a head has at most
    /// `MAX_INTERVAL_SYNCS_PER_HEAD`.
    proofs_ahead_awaiting_verdict: HashMap<ProofCheckId, ProofAheadCheck>,
    /// The request for proven ranges, or for their digests, a peer has not answered yet
    /// (design §8.5): one at a time.
    proven_ranges_request: Option<ProvenRangesRequest>,
    /// When each peer was last asked for proven ranges, in seconds since the Unix epoch.
    proven_ranges_asked_at: HashMap<PeerId, u64>,
    /// When a peer at each address was last asked for proven ranges, for the addresses asked
    /// within the last [`PROVEN_RANGES_ASK_INTERVAL_SECS`]. It outlives the peer, so that one
    /// that reconnects is not asked sooner than one that stayed.
    proven_ranges_asked_at_ip: HashMap<IpAddr, u64>,
    /// The peers that let a request for proven ranges, or for their digests, pass its deadline
    /// and have not answered since, each with what it was asked for. None is asked again
    /// until its answer comes: a reply names no request, so the answer to a second request
    /// could not be told from the late answer to the first.
    proven_ranges_unanswered: HashMap<PeerId, ProvenChainPart>,
    /// Whether the node has caught up with the network since it started (design §3.7). Once
    /// set it stays set, and no sync by signatures pauses production.
    has_caught_up: bool,
    /// The interval the node is syncing from proofs, if it is (design §8.5): one at a time.
    interval_sync: Option<IntervalSync>,
    /// The syncs of an interval started at the head, and the peers that declined one there
    /// (design §8.5): the node syncs by signatures only once every peer with more work has
    /// declined, or once `MAX_INTERVAL_SYNCS_PER_HEAD` of them counted.
    interval_attempts: IntervalAttempts,
    /// The range end up to which the node has replaced the signatures its proven chain covers
    /// since it started, and its height (design §8.7); genesis at a start.
    replaced_signatures_to: (BlockHash, Height),
    /// Whether [`Self::warn_if_outdated`] has logged its warning.
    outdated_warning_logged: bool,
    /// The last decided block for which [`Self::may_follow`] has logged that a chain with more
    /// work leaves it.
    heavier_chain_logged_at: Option<BlockHash>,
    /// The last block [`Self::warn_of_a_block_no_peer_gives`] warned of.
    block_no_peer_gives: Option<BlockHash>,
}

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Starts from `storage` with an empty pool (design §5.3 E9), or writes genesis
    /// and the genesis accounts on an empty storage (design §6.6). `now` is seconds since the
    /// Unix epoch.
    ///
    /// # Errors
    ///
    /// The stored chain is inconsistent, has a different genesis or upgrade at some height,
    /// or left the block its finality windows decided last.
    ///
    /// # Panics
    ///
    /// If `config` fails [`NodeConfig::validate`].
    pub fn new(
        config: NodeConfig,
        mut storage: S,
        rules: R,
        now: u64,
    ) -> Result<Self, ChainRecoveryError> {
        config.validate().expect("invalid node config");
        let genesis = config.genesis_header(&rules);
        let mut chain = match ChainIndex::from_storage(&storage)? {
            Some(chain) => {
                let stored = chain.genesis_hash();
                let expected = genesis.hash();
                if stored != expected {
                    return Err(ChainRecoveryError::OtherGenesis { stored, expected });
                }
                // Before fork choice, which could mark blocks of another upgrade invalid for good.
                chain.check_upgrades(config.upgrades)?;
                chain
            }
            None => {
                let chain = ChainIndex::new(genesis);
                let head = chain.head();
                let mut ops = vec![
                    WriteOp::PutBlock {
                        block_hash: head.hash,
                        stored: *chain
                            .get(head.hash)
                            .expect("ChainIndex::new inserted its genesis head"),
                        aux_pow: None,
                        transactions: vec![],
                    },
                    WriteOp::ConnectHead { head },
                ];
                ops.extend(config.genesis_accounts.iter().map(|(address, balance)| {
                    WriteOp::PutStateRow(StateRow::Account(
                        *address,
                        AccountRecord {
                            balance: *balance,
                            nonce: Nonce(0),
                            waiting_fees: Amount(0),
                            cancel_count: CancelCount(0),
                        },
                    ))
                }));
                storage.write(ops);
                chain
            }
        };
        let finality = match config.finality {
            None => None,
            Some(params) => {
                let mut state = storage
                    .finality_state()
                    .unwrap_or_else(|| FinalityState::at_genesis(chain.genesis_hash()));
                let decided = state.decided;
                // A halt is said again at each start: it waits for a person.
                if state.halted_start_secs.is_some() {
                    error!(target: "finality", %decided, "{FINALITY_HALTED}");
                }
                // A run without `finality` keeps the row and follows the work wherever it goes.
                if !chain.is_on_main_chain(decided) {
                    return Err(ChainRecoveryError::LeftDecidedBlock(decided));
                }
                chain.set_decided_floor(decided);
                // An ancestor of the decided block, so on the current chain as that one is.
                chain.set_header_floor(state.last_final);
                // The node did not hear what competed with these headers while it was
                // stopped: the next window that pins decides them all (design §4.10 step 5).
                let mut ops: Vec<WriteOp> = chain
                    .make_synced_above(state.last_final)
                    .into_iter()
                    .map(|block_hash| WriteOp::SetArrivalSynced { block_hash })
                    .collect();
                if !state.pending_pins.is_empty() {
                    state.pending_pins.clear();
                    ops.push(WriteOp::PutFinalityState(state.clone()));
                }
                if !ops.is_empty() {
                    storage.write(ops);
                }
                Some(Finality::new(params, state, &chain))
            }
        };
        // Time spent down halves nothing: the table keeps no time.
        let scores = PeerScores::new(storage.peer_scores(), now);
        let proven_head = ProvenHead::from_storage(&storage, &chain);
        let genesis = (chain.genesis_hash(), Height::GENESIS);
        let mut node = Self {
            executor: Executor::new(config.account_cache_size),
            pool: TxPool::new(config.max_pool_bytes),
            valid_signatures: RecentSet::new(config.invalid_cache_size),
            invalid_signatures: RecentSet::new(config.invalid_cache_size),
            config,
            storage,
            rules,
            chain,
            finality,
            refused_branches: RecentSet::new(REFUSED_BRANCHES_REMEMBERED),
            pending: PendingBlocks::new(),
            announced: RecentSet::new(ANNOUNCED_RETENTION),
            in_flight: InFlightRequests::default(),
            delayed_requests: HashMap::new(),
            delayed_batches: HashMap::new(),
            next_delayed_batch: 0,
            peers: HashMap::new(),
            scores,
            returning: Vec::new(),
            touched: BTreeSet::new(),
            undone_since_head_change: false,
            submitted_since_head_change: BTreeSet::new(),
            producer: None,
            own_blocks: RecentSet::new(OWN_BLOCKS_REMEMBERED),
            head_is_best_stored_block: false,
            metrics: NodeMetrics::default(),
            actions: Vec::new(),
            last_control_send: HashMap::new(),
            proof_verifier: None,
            proven_head,
            num_proven_head_changes: 0,
            num_proof_checks: 0,
            extensions_awaiting_verdict: HashMap::new(),
            proof_ahead: None,
            proofs_ahead_awaiting_verdict: HashMap::new(),
            proven_ranges_request: None,
            proven_ranges_asked_at: HashMap::new(),
            proven_ranges_asked_at_ip: HashMap::new(),
            proven_ranges_unanswered: HashMap::new(),
            has_caught_up: false,
            interval_sync: None,
            interval_attempts: IntervalAttempts::at(genesis.0),
            replaced_signatures_to: genesis,
            outdated_warning_logged: false,
            heavier_chain_logged_at: None,
            block_no_peer_gives: None,
        };
        node.activate_best_chain(None, now);
        Ok(node)
    }

    pub const fn config(&self) -> &NodeConfig {
        &self.config
    }

    pub const fn storage(&self) -> &S {
        &self.storage
    }

    /// Gives the storage back, e.g. to restart a node on it (design §5.3 E9).
    pub fn into_storage(self) -> S {
        self.storage
    }

    pub const fn chain(&self) -> &ChainIndex {
        &self.chain
    }

    pub const fn pool(&self) -> &TxPool {
        &self.pool
    }

    pub const fn pending(&self) -> &PendingBlocks {
        &self.pending
    }

    pub fn metrics(&self) -> NodeMetrics {
        NodeMetrics {
            pool_bytes: count_of(self.pool.bytes()),
            held_bytes: count_of(self.pending.held_bytes()),
            ..self.metrics
        }
    }

    pub fn head(&self) -> ChainHead {
        self.chain.head()
    }

    /// What the finality windows decided (design §4.10); `None` on a node that runs none.
    pub fn finality_state(&self) -> Option<&FinalityState> {
        self.finality.as_ref().map(Finality::state)
    }

    /// The account's record at the head (design §4.2, `view`).
    pub fn account(&self, address: Address) -> AccountRecord {
        self.executor.view(&self.storage, address)
    }

    /// Resolve the policy and any pending change at the canonical head.
    pub fn account_policy_state(
        &self,
        address: Address,
        include_watcher_delay_level: bool,
    ) -> PolicyStateAtHead {
        let now = self.chain.head_timestamp();
        let row = self.storage.account_policy_state(address);
        let mut rows = WatcherRows::default();
        let view = row
            .as_ref()
            .map(|policy| rows.in_force(policy, now, |id| self.storage.watcher(id)));
        let history_watchers = row
            .as_ref()
            .map_or_else(Vec::new, |policy| policy.activation_watchers(now).to_vec());
        let watcher_alert_levels = include_watcher_delay_level.then(|| {
            let active = view.map_or(PolicyRef::Initial, |view| PolicyRef::Stored(view.active));
            rows.read_missing(active.watchers(), |id| self.storage.watcher(id));
            active
                .watchers()
                .iter()
                .map(|&id| {
                    rows.row(id)
                        .current()
                        .map_or(Delay::Zero, |alert| alert.level())
                })
                .collect()
        });
        // The account may be one of the watchers read above.
        rows.read_missing(&[address], |id| self.storage.watcher(id));
        let watcher = rows.into_row(address);
        PolicyStateAtHead {
            watcher_alert_levels,
            history_watchers,
            active: view.map(|v| v.active.clone()),
            pending: view.and_then(|v| v.pending.map(|(p, t)| (p.clone(), t))),
            watcher,
        }
    }

    /// Startup finishes fork choice before exposing the head (design §5.3 E9).
    pub const fn head_is_best_stored_block(&self) -> bool {
        self.head_is_best_stored_block
    }

    /// The transaction's inclusion on the current chain, if any.
    pub fn tx_inclusion(&self, tx_hash: TxHash) -> Option<TxInclusion> {
        self.storage
            .blocks_including(tx_hash)
            .into_iter()
            .find_map(|(block_hash, position)| {
                Some(TxInclusion {
                    block_hash,
                    height: self.chain.main_chain_height(block_hash)?,
                    position,
                })
            })
    }

    /// Where the delayed transfer requested by `tx_hash` stands at the head, from its entries in
    /// the status index ([`transfer_status::delayed_status`]):
    /// `None` for a transaction that requested no delayed transfer on the current chain; else
    /// its state, waiting, released or dropped.
    ///
    /// # Errors
    ///
    /// [`DelayedStatusError`] for an inconsistent history.
    pub fn delayed_status(
        &self,
        tx_hash: TxHash,
    ) -> Result<Option<DelayedStatus>, DelayedStatusError> {
        transfer_status::delayed_status(self.storage.transfer_status(tx_hash), |block_hash| {
            self.chain.main_chain_height(*block_hash)
        })
    }

    pub fn peer(&self, peer: PeerId) -> Option<&Peer> {
        self.peers.get(&peer)
    }

    /// The connected peers. A feeler connection, which only tests an address, is none.
    pub fn num_peers(&self) -> usize {
        self.peers
            .values()
            .filter(|peer| peer.kind != ConnectionKind::Feeler)
            .count()
    }

    /// Whether a connected peer has requested transaction relay in its handshake on a
    /// connection that is not for blocks alone.
    pub fn has_pool_peer(&self) -> bool {
        self.peers.values().any(Peer::is_pool_peer)
    }

    /// The connected peers by who opened the connection; the two counts add up to
    /// [`Self::num_peers`].
    pub fn peer_counts(&self) -> PeerCounts {
        let num_inbound = self
            .peers
            .values()
            .filter(|peer| peer.direction == Direction::Inbound)
            .count();
        PeerCounts {
            num_inbound,
            // A feeler is a connection the node dialed, so none is inbound.
            num_outbound: self
                .num_peers()
                .checked_sub(num_inbound)
                .expect("the inbound peers are among the peers counted"),
        }
    }

    /// The current template while production is active: what every candidate is made from,
    /// whatever reward address it pays.
    pub fn template(&self) -> Option<&Arc<SharedTemplate>> {
        self.producer
            .as_ref()
            .and_then(|producer| producer.template.as_ref())
    }

    /// Whether `ip` is banned at `now` (design §4.8).
    pub fn is_banned(&self, ip: IpAddr, now: u64) -> bool {
        self.scores.refused_until(ip, now).is_some()
    }

    /// The number of addresses in the score table, as of the last halving applied.
    pub fn num_scores(&self) -> usize {
        self.scores.len()
    }

    /// The bad points of `ip` at `now`.
    pub fn score(&self, ip: IpAddr, now: u64) -> u8 {
        self.scores.score(ip, now)
    }

    /// Whether no sync with a peer is under way (design §3.7). A producer that has caught up
    /// once goes on producing during a sync by signatures.
    pub fn is_synced(&self) -> bool {
        self.interval_sync.is_none() && self.peers.values().all(|peer| !peer.is_syncing())
    }

    /// Whether a sync is under way that a header backs: the node holds a header it checked,
    /// its proof of work included (design §3.5 step 1), whose block it has not stored. The
    /// block is still to be fetched in a peer's sync, or is one of an interval synced from
    /// proofs (design §8.5), fetched or not, which is written whole once its proof verifies.
    /// Unlike a sync that has only asked ([`Self::is_synced`]), which the work a `Handshake`
    /// claims starts, this takes headers that carry their work. A sync that waits for a block
    /// its peer pruned does not count: only another peer can move it on.
    pub fn has_header_backed_sync(&self) -> bool {
        self.interval_sync
            .as_ref()
            .is_some_and(IntervalSync::holds_a_header)
            || self
                .peers
                .values()
                .any(|peer| peer.has_blocks_to_fetch() && !peer.waits_for_a_pruned_block())
    }

    /// Whether a sync with `peer` is under way: a header sync or a block-by-block download
    /// from it, or the sync of an interval from proofs (design §8.5), which is with one peer.
    /// One that waits for a block the peer pruned is under way only while a `GetHeaders` to the
    /// peer is in flight.
    pub fn is_syncing_with(&self, peer: PeerId) -> bool {
        self.interval_sync
            .as_ref()
            .is_some_and(|sync| sync.peer == peer)
            || self.peers.get(&peer).is_some_and(Peer::is_sync_moving)
    }

    /// Takes the actions emitted since the last call, in order.
    pub fn drain_actions(&mut self) -> Vec<Action> {
        self.last_control_send.clear();
        std::mem::take(&mut self.actions)
    }

    // Events.

    /// The connection to a new peer at `address` is up: send our `Handshake` (design §2.1),
    /// which carries `connection_nonce`, a random number the caller draws for each connection,
    /// and `address`, for the peer to learn how it is seen.
    pub fn peer_connected(
        &mut self,
        peer: PeerId,
        address: SocketAddr,
        direction: Direction,
        connection_nonce: ConnectionNonce,
        now: u64,
    ) {
        let kind = ConnectionKind::FullRelay;
        self.connect_peer(peer, address, direction, kind, connection_nonce, now);
    }

    /// [`Self::peer_connected`] for a peer the caller dialed for blocks alone (design §1.1):
    /// the `Handshake` says the node wants no transaction announcements, and the node sends
    /// the peer none and takes none from it.
    pub fn blocks_only_peer_connected(
        &mut self,
        peer: PeerId,
        address: SocketAddr,
        connection_nonce: ConnectionNonce,
        now: u64,
    ) {
        let (direction, kind) = (Direction::Outbound, ConnectionKind::BlocksOnly);
        self.connect_peer(peer, address, direction, kind, connection_nonce, now);
    }

    /// [`Self::peer_connected`] for a feeler connection (design §1.1): one the caller dialed
    /// only to test `address`, and closes once the peer's `Handshake` is taken. The node
    /// starts no sync with the peer and announces it no transaction.
    pub fn feeler_connected(
        &mut self,
        peer: PeerId,
        address: SocketAddr,
        connection_nonce: ConnectionNonce,
        now: u64,
    ) {
        let (direction, kind) = (Direction::Outbound, ConnectionKind::Feeler);
        self.connect_peer(peer, address, direction, kind, connection_nonce, now);
    }

    fn connect_peer(
        &mut self,
        peer: PeerId,
        address: SocketAddr,
        direction: Direction,
        kind: ConnectionKind,
        connection_nonce: ConnectionNonce,
        now: u64,
    ) {
        let ip = address.ip();
        if self.is_banned(ip, now) {
            self.actions.push(Action::Disconnect {
                peer,
                reason: DisconnectReason::Banned,
            });
            return;
        }
        let mut state = Peer::new(
            ip,
            direction,
            now,
            connection_nonce,
            self.config.handshake_deadline(now),
            self.config.known_inventory_size,
        );
        state.kind = kind;
        self.peers.insert(peer, state);
        let head = self.chain.head();
        self.send(
            peer,
            Message::Handshake(Handshake {
                version: self.config.protocol_version,
                chain_id: self.config.chain_id,
                relay_txs: self.config.relay_txs && kind != ConnectionKind::BlocksOnly,
                head: head.hash,
                work: head.total_work,
                nonce: connection_nonce,
                observed_address: PeerAddress::new(address),
            }),
        );
    }

    /// The transport lost the peer.
    pub fn peer_disconnected(&mut self, peer: PeerId, now: u64) {
        self.update_caught_up(now);
        self.remove_peer(peer, now);
    }

    /// The transport found `peer` at fault: disconnect it for `reason`.
    pub fn peer_faulted(&mut self, peer: PeerId, reason: DisconnectReason, now: u64) {
        self.update_caught_up(now);
        if self.peers.contains_key(&peer) {
            self.disconnect(peer, reason, now);
        }
    }

    /// A message arrived from `peer`.
    pub fn handle_message(&mut self, peer: PeerId, message: Message, now: u64) {
        self.update_caught_up(now);
        if !self.peers.contains_key(&peer) {
            return;
        }
        if let Message::Handshake(handshake) = message {
            self.on_handshake(peer, handshake, now);
            return;
        }
        if !self.peers[&peer].is_handshaken() {
            self.disconnect(peer, DisconnectReason::MessageBeforeHandshake, now);
            return;
        }
        if let Some(kind) = ReplyKind::of(&message)
            && let Some(state) = self.peers.get_mut(&peer)
            && !state.take_reply(kind)
        {
            self.minor_fault(peer, now);
            if !self.peers.contains_key(&peer) {
                return;
            }
        }
        match message {
            Message::Handshake(_) => unreachable!("handled above"),
            Message::TxAnnounce(tx_hashes) => self.on_tx_announce(peer, &tx_hashes, now),
            Message::GetTxs(tx_hashes) => self.on_get_txs(peer, &tx_hashes),
            Message::GetListedTxs(entries) => self.on_get_listed_txs(peer, &entries),
            Message::Txs(reply) => self.on_txs(peer, reply, now),
            Message::BlockAnnounce(block) => {
                self.mark_known(peer, block.hash().0);
                self.on_block(peer, block, BlockOrigin::Announce, now);
            }
            Message::HeaderAnnounce(announced) => {
                self.mark_known(peer, announced.hash().0);
                self.on_header_announce(peer, *announced, now);
            }
            Message::GetHeaders(request) => self.on_get_headers(peer, &request, now),
            Message::Headers(headers) => self.on_headers(peer, headers, now),
            Message::GetBlockTxHashes(block_hashes) => {
                self.on_get_block_tx_hashes(peer, &block_hashes)
            }
            Message::BlockTxHashes(reply) => self.on_block_tx_hashes(peer, reply, now),
            Message::GetBodies(tx_hashes) => self.on_get_bodies(peer, &tx_hashes),
            Message::Bodies(reply) => self.on_bodies(peer, reply, now),
            Message::GetProvenRanges(after) => self.on_get_proven_ranges(peer, after),
            Message::ProvenRanges(reply) => self.on_proven_ranges(peer, reply, now),
            Message::GetRangeDigests(after) => self.on_get_range_digests(peer, after),
            Message::RangeDigests(reply) => self.on_range_digests(peer, reply, now),
            // The transport asks and answers these (design §1.4, §1.5): it has the clock that
            // times them and the address book. One that reaches the node changes nothing.
            Message::Ping(_) | Message::Pong(_) | Message::GetAddr | Message::Addr(_) => {}
        }
        self.forget_past_held_cap(now);
    }

    /// Runs timeouts, pool expiry, the halving of scores, sync maintenance and the stop of
    /// production nobody asks for, and notes when the node has caught up.
    pub fn tick(&mut self, now: u64) {
        self.advance_finality(now);
        // A metric (`duration_counts.rs`): no decision reads it.
        let started = Instant::now();
        self.halve_scores(now);
        self.stop_idle_production(now);
        self.update_caught_up(now);
        self.handle_held_announces(now);

        // A peer that owes a sync reply keeps the node from being synced (design §3.7), so it is
        // given up on, in the order of the peer IDs.
        let mut overdue_peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, state)| state.is_sync_reply_overdue(now))
            .map(|(peer, _)| *peer)
            .collect();
        overdue_peers.sort();
        for peer in overdue_peers {
            self.disconnect(peer, DisconnectReason::SyncRequestTimedOut, now);
        }

        let mut silent_peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, state)| state.is_handshake_overdue(now))
            .map(|(peer, _)| *peer)
            .collect();
        silent_peers.sort();
        for peer in silent_peers {
            self.disconnect(peer, DisconnectReason::HandshakeTimedOut, now);
        }

        let timed_out: Vec<TxHash> = self
            .in_flight
            .iter()
            .filter(|(_, request)| request.deadline <= now)
            .map(|(tx_hash, _)| *tx_hash)
            .collect();
        // One fault for all a peer is late with at once, not one per transaction.
        let late_peers: BTreeSet<PeerId> = timed_out
            .iter()
            .filter_map(|tx_hash| self.in_flight.get(tx_hash))
            .filter(|request| request.is_for_an_announcement())
            .map(|request| request.asked())
            .collect();
        for tx_hash in timed_out {
            self.retry_from_fallback(tx_hash, now);
        }
        for peer in late_peers {
            self.minor_fault(peer, now);
        }
        // The requests that timed out left room with their peers, in the order of the peer IDs.
        let mut peers_with_waiting_tx_announces: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, state)| !state.waiting_tx_announces.is_empty())
            .map(|(peer, _)| *peer)
            .collect();
        peers_with_waiting_tx_announces.sort();
        for peer in peers_with_waiting_tx_announces {
            self.request_waiting_tx_announces(peer, now);
        }

        let cutoff = now.saturating_sub(
            self.config
                .pending_forget_intervals
                .saturating_mul(self.config.block_interval_secs),
        );
        for block_hash in self.pending.received_before(cutoff) {
            if self.pending.contains(block_hash) {
                self.drop_pending_subtree(block_hash, false, now);
            }
        }
        // After the timeouts above, which may just have given a request up, and after the
        // blocks too old to ask for are gone.
        self.ask_announcers_again(now);

        // A sync can wait with no request in flight: for the peer's backlog to drain, which
        // counts the pending blocks it announced. Those end without an event that names the
        // sync (they are forgotten above, or another peer completes them), so the sync is
        // looked at again here. Whatever it then asks for has a deadline.
        let mut syncing_peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, state)| state.is_syncing())
            .map(|(peer, _)| *peer)
            .collect();
        syncing_peers.sort();
        for peer in syncing_peers {
            self.advance_sync(peer, now);
        }
        self.warn_of_a_block_no_peer_gives();

        self.age_out(now);
        self.interval_sync_tick(now);
        self.proven_ranges_tick(now);
        self.replace_signatures_tick();
        self.prune_by_depth_tick(now);

        // Last: aging the pool can move transactions a pending block lists into `held`.
        self.forget_past_held_cap(now);
        self.metrics.tick_durations.observe(started.elapsed());
    }

    // Handshake (design §2.1).

    fn on_handshake(&mut self, peer: PeerId, handshake: Handshake, now: u64) {
        if self.peers[&peer].is_handshaken() {
            self.disconnect(peer, DisconnectReason::DuplicateHandshake, now);
            return;
        }
        // Only the node knows the numbers it sent, so one that comes back came from the node
        // itself: `peer` and the connection the number was sent on are the two ends of a
        // connection the node opened to its own address. Both end here, whichever end's
        // handshake arrives first, so that neither counts as a peer that answered.
        // A number sent to one peer that dialed the node and come back from another that
        // dialed it is neither: the first peer's node passed it on.
        let is_outbound = self.peers[&peer].direction == Direction::Outbound;
        let sent_on = self
            .peers
            .iter()
            .find(|(_, state)| {
                state.connection_nonce == handshake.nonce
                    && (is_outbound || state.direction == Direction::Outbound)
            })
            .map(|(other_end, _)| *other_end);
        if let Some(other_end) = sent_on {
            self.disconnect(peer, DisconnectReason::SelfConnection, now);
            if other_end != peer {
                self.disconnect(other_end, DisconnectReason::SelfConnection, now);
            }
            return;
        }
        if handshake.chain_id != self.config.chain_id {
            self.disconnect(
                peer,
                DisconnectReason::WrongNetwork {
                    theirs: handshake.chain_id,
                },
                now,
            );
            return;
        }
        // The next block's upgrade, not the head's: the peer cannot give or take that block.
        let next_upgrade = self.config.upgrades.at(self.chain.head().next_height());
        if handshake.version < next_upgrade.min_version {
            self.disconnect(
                peer,
                DisconnectReason::OutdatedPeer {
                    theirs: handshake.version,
                },
                now,
            );
            return;
        }
        let state = self.peers.get_mut(&peer).expect("checked above");
        state.relay_txs = Some(handshake.relay_txs);
        state.version = Some(handshake.version);
        state.claimed_head = Some(handshake.head);
        state.claimed_work = handshake.work;
        // The handshake is all a feeler connection is for: the caller closes it now.
        if state.kind == ConnectionKind::Feeler {
            return;
        }
        self.warn_if_outdated();
        if handshake.work > self.chain.head().total_work {
            self.start_sync_with(peer, now);
        }
    }

    /// Called at each handshake. Logs a warning, once per run, when more than half of the
    /// connected peers this node dialed announced a newer version than its own. Peers that
    /// dialed the node do not count: anyone can open many such connections (design item 38).
    fn warn_if_outdated(&mut self) {
        if self.outdated_warning_logged {
            return;
        }
        let own_version = self.config.protocol_version;
        let mut num_newer_peers: usize = 0;
        let mut num_other_peers: usize = 0;
        for state in self.peers.values() {
            if state.direction != Direction::Outbound {
                continue;
            }
            // A peer that has not announced its version yet counts among the others.
            let is_newer = state.version.is_some_and(|version| version > own_version);
            let num_peers = if is_newer {
                &mut num_newer_peers
            } else {
                &mut num_other_peers
            };
            *num_peers = num_peers.checked_add(1).expect("the peers are in memory");
        }
        if num_newer_peers > num_other_peers {
            warn!(target: "producer::peers", "most peers this node dials run a newer version: update your node");
            self.outdated_warning_logged = true;
        }
    }

    // Peers and sending.

    /// Whether `peer` is connected and new ([`Peer::is_new`]).
    fn is_new(&self, peer: PeerId, now: u64) -> bool {
        self.peers
            .get(&peer)
            .is_some_and(|state| state.is_new(now, self.config.inbound_tx_wait_secs))
    }

    /// Whether the node leaves `peer` out when it asks for proofs: `peer` is new and an
    /// established peer is connected. A failing proof costs a verification, and a new
    /// connection costs its maker nothing.
    fn is_left_out_of_proofs(&self, peer: PeerId, now: u64) -> bool {
        self.is_new(peer, now)
            && self
                .peers
                .iter()
                .any(|(other, state)| state.is_handshaken() && !self.is_new(*other, now))
    }

    fn send(&mut self, peer: PeerId, message: Message) {
        let hashes: Vec<Digest> = match &message {
            Message::TxAnnounce(tx_hashes) => tx_hashes.iter().map(|tx_hash| tx_hash.0).collect(),
            Message::BlockAnnounce(block) => vec![block.hash().0],
            Message::HeaderAnnounce(announced) => vec![announced.hash().0],
            Message::Txs(reply) => reply
                .txs
                .iter()
                .map(|tx| tx.tx_hash(self.config.chain_id).0)
                .collect(),
            _ => Vec::new(),
        };
        debug_assert!(
            !matches!(&message, Message::TxAnnounce(tx_hashes) if tx_hashes.len() > MAX_TX_HASHES_PER_ANNOUNCE)
        );
        if let Some(state) = self.peers.get_mut(&peer) {
            for hash in hashes {
                state.known_inventory.insert(hash);
            }
        }
        if message.channel() == Channel::Control {
            // A transaction announcement or request joins the control message queued to the
            // peer just before it, up to the list's limit (design §2, "One message for
            // many hashes"). One event can announce or ask for many transactions one at a time: a
            // reply of a block's transactions puts each in the pool, and a peer that goes away
            // hands each of its requests to a fallback. One message per transaction fills the
            // peer's send queue, and the service drops a peer whose queue is full. Only
            // consecutive messages join, so the order stays as sent.
            if let Some(&index) = self.last_control_send.get(&peer)
                && let Some(Action::Send {
                    message: queued, ..
                }) = self.actions.get_mut(index)
                && append_tx_hashes(queued, &message)
            {
                return;
            }
            self.last_control_send.insert(peer, self.actions.len());
        }
        // Counted for each message that goes out: a request joined to the one before is not one.
        if let Some(kind) = ReplyKind::asked_by(&message)
            && let Some(state) = self.peers.get_mut(&peer)
        {
            state.expect_reply(kind);
        }
        self.actions.push(Action::Send { peer, message });
    }

    /// Records that `peer` has `hash`.
    fn mark_known(&mut self, peer: PeerId, hash: Digest) {
        if let Some(state) = self.peers.get_mut(&peer) {
            state.known_inventory.insert(hash);
        }
    }

    /// Handshaken peers, skipping those known to have `hash`, in id order.
    fn handshaken_peers(&self, except_known: Option<Digest>) -> Vec<PeerId> {
        let mut peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.is_handshaken())
            .filter(|(_, peer)| {
                except_known.is_none_or(|hash| !peer.known_inventory.contains(&hash))
            })
            .map(|(id, _)| *id)
            .collect();
        peers.sort();
        peers
    }

    /// Pool peers other than `except` not known to have `hash`, in id order.
    fn pool_peers(&self, except: Option<PeerId>, hash: Digest) -> Vec<PeerId> {
        let mut peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(id, peer)| Some(**id) != except && peer.is_pool_peer())
            .filter(|(_, peer)| !peer.known_inventory.contains(&hash))
            .map(|(id, _)| *id)
            .collect();
        peers.sort();
        peers
    }

    fn disconnect(&mut self, peer: PeerId, reason: DisconnectReason, now: u64) {
        let ip = self.peers.get(&peer).map(|state| state.ip);
        self.remove_peer(peer, now);
        self.actions.push(Action::Disconnect { peer, reason });
        let points = reason.points();
        if let Some(ip) = ip
            && points > 0
            && let Some(until) = self.add_points(ip, points, now)
        {
            self.actions.push(Action::Ban { peer, ip, until });
        }
    }

    /// Applies the halvings due by `now`, in memory and in storage. An entry that reaches zero
    /// is deleted, so neither table grows with the faults ever seen (design §4.8).
    fn halve_scores(&mut self, now: u64) {
        let halvings = self.scores.halvings_due(now);
        if halvings > 0 {
            for state in self.peers.values_mut() {
                state.bad_points = halved(state.bad_points, halvings);
            }
        }
        let changed = self.scores.halve_due(now);
        if changed.is_empty() {
            return;
        }
        let ops = changed
            .into_iter()
            .map(|(ip, score)| {
                if score == 0 {
                    WriteOp::DeleteScore { ip }
                } else {
                    WriteOp::PutScore { ip, score }
                }
            })
            .collect();
        self.storage.write(ops);
    }

    /// Adds bad points to `ip`. Returns when its refusal ends, if it is now refused. The
    /// node's policy, not a protocol rule.
    fn add_points(&mut self, ip: IpAddr, points: u8, now: u64) -> Option<u64> {
        self.halve_scores(now);
        let score = self.scores.add(ip, points);
        self.storage.write(vec![WriteOp::PutScore { ip, score }]);
        self.scores.refused_until(ip, now)
    }

    /// Disconnects and penalizes a peer that sent an invalid authorization.
    fn ban(&mut self, peer: PeerId, now: u64) {
        self.disconnect(peer, DisconnectReason::InvalidAuthorization, now);
    }

    /// Adds a point to the peer and to its address. The peer is disconnected for its own
    /// faults alone, however many others at its address have.
    fn minor_fault(&mut self, peer: PeerId, now: u64) {
        self.halve_scores(now);
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        // Saturating is the safe side of a local bound: the peer is disconnected.
        state.bad_points = state.bad_points.saturating_add(MINOR_FAULT_POINTS);
        let (ip, bad_points) = (state.ip, state.bad_points);
        let until = self.add_points(ip, MINOR_FAULT_POINTS, now);
        if bad_points >= REFUSAL_SCORE {
            self.disconnect(peer, DisconnectReason::RepeatedMinorFaults, now);
        }
        if let Some(until) = until {
            self.actions.push(Action::Ban { peer, ip, until });
        }
    }

    /// Forgets a peer: its in-flight requests move to their fallbacks.
    fn remove_peer(&mut self, peer: PeerId, now: u64) {
        let Some(removed) = self.peers.remove(&peer) else {
            return;
        };
        let mut to_retry = Vec::new();
        for (tx_hash, request) in self.in_flight.iter_mut() {
            request.forget(peer);
            if request.asked() == peer {
                to_retry.push(*tx_hash);
            }
        }
        for tx_hash in to_retry {
            self.retry_from_fallback(tx_hash, now);
        }
        // Its count went with it: left an announcer, a peer connected under the same ID
        // would be uncounted for a request it never announced. Every delayed request is
        // walked, so only for a peer that is an announcer of one.
        if removed.num_delayed_tx_announces > 0 {
            for announcers in self.delayed_requests.values_mut() {
                announcers.retain(|announcer| *announcer != peer);
            }
        }
        self.forget_proven_ranges_peer(peer);
        self.interval_attempts.forget(peer);
        self.forget_interval_sync_peer(peer, now);
        self.resume_production(now);
    }

    /// Builds a template if the node has none and may produce again.
    fn resume_production(&mut self, now: u64) {
        if self.template().is_none() {
            self.rebuild_template(now);
        }
    }
}

/// Appends the hashes or entries of `message` to `queued` when both are transaction
/// announcements, both requests for any copy or both requests for listed copies, and they fit
/// under the kind's limit ([`MAX_TX_HASHES_PER_ANNOUNCE`], [`MAX_TX_HASHES_PER_REQUEST`]). Returns
/// whether they were appended; `queued` is unchanged otherwise.
fn append_tx_hashes(queued: &mut Message, message: &Message) -> bool {
    match (queued, message) {
        (Message::TxAnnounce(queued_hashes), Message::TxAnnounce(tx_hashes)) => {
            append_within(queued_hashes, tx_hashes, MAX_TX_HASHES_PER_ANNOUNCE)
        }
        (Message::GetTxs(queued_hashes), Message::GetTxs(tx_hashes)) => {
            append_within(queued_hashes, tx_hashes, MAX_TX_HASHES_PER_REQUEST)
        }
        (Message::GetListedTxs(queued_entries), Message::GetListedTxs(entries)) => {
            append_within(queued_entries, entries, MAX_TX_HASHES_PER_REQUEST)
        }
        _ => false,
    }
}

/// Appends `items` to `queued` if the two fit under `limit` together. Returns whether they
/// were appended; `queued` is unchanged otherwise.
fn append_within<T: Clone>(queued: &mut Vec<T>, items: &[T], limit: usize) -> bool {
    if queued.len() + items.len() > limit {
        return false;
    }
    queued.extend_from_slice(items);
    true
}

/// The address the row is under. The delayed transfer queue and its counter have no address.
fn touched_address(row: &StateRow) -> Option<Address> {
    match row {
        StateRow::Account(address, _)
        | StateRow::AccountPolicyState(address, _)
        | StateRow::Watcher(address, _) => Some(*address),
        StateRow::DelayedTransfer(..) | StateRow::DelayedSequence(_) => None,
    }
}

/// Timestamps strictly increase along a chain, so the chain's time never goes back and a
/// difficulty period never measures a negative time. None is above [`MAX_BLOCK_TIMESTAMP`],
/// so every time a rule computes from one fits a `u64`.
fn check_timestamp(header: &BlockHeader, parent: &StoredHeader) -> Result<(), HeaderRefusal> {
    if header.timestamp <= parent.header.timestamp {
        return Err(HeaderRefusal::Violation(
            DisconnectReason::TimestampNotAfterParent,
        ));
    }
    if header.timestamp > MAX_BLOCK_TIMESTAMP {
        return Err(HeaderRefusal::Violation(
            DisconnectReason::TimestampPastBound,
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "node_test.rs"]
mod node_test;
