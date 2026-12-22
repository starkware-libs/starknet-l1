//! The service loop: runs a [`Node`] on real sockets. It accepts and dials peers through the
//! [`PeerManager`], reads messages into the node, carries out its actions, and exposes the
//! node to the rest of the process through a [`NodeHandle`].

use core::fmt;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_p2p::authorization_record::SignerKeys;
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::chain::{ChainIndex, ForkRange, Forks};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::hash::{Address, BlockHash, TxHash};
use starknet_pq_p2p::message::{Channel, Message};
use starknet_pq_p2p::node::{
    Action, AddressCandidate, AdmissionRules, AuxProofRefusal, CandidateRefusal,
    ExtendProvenChainError, Node, NodeMetrics, PolicyStateAtHead, ProvenEndProof, ProvenHead,
    SubmitOutcome, TxInclusion,
};
use starknet_pq_p2p::peer::{Direction, PeerCounts};
use starknet_pq_p2p::producer::SharedTemplate;
use starknet_pq_p2p::proof_check::ProofCheckId;
use starknet_pq_p2p::proven_ranges_reply::RangeListing;
use starknet_pq_p2p::release_outcome::ReleaseListEntry;
use starknet_pq_p2p::rules::ConsensusRules;
use starknet_pq_p2p::storage::{AccountRecord, BlockBody, ChainHead, Storage, StoredHeader};
use starknet_pq_p2p::transaction::Transaction;
use starknet_pq_p2p::transfer_status::{DelayedStatus, DelayedStatusError};
use starknet_pq_p2p::tx_list_entry::{TxListEntry, listed_tx_hashes};
use starknet_pq_p2p::units::{Height, NetworkId, PeerId};
use starknet_pq_pow::aux_pow::AuxPow;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tracing::{debug, info, warn};

use crate::framing::{encode_frame, read_message};
use crate::message_stats::{MessageKindStats, MessageStats, NUM_MESSAGE_KINDS};
use crate::peer_manager::{PeerManager, PeerManagerConfig};
use crate::proof_check_stats::{ProofCheckCounts, ProofCheckStats};
use crate::transport::{PeerLink, SessionAuthenticator, accept_peer, accept_stream, dial};
use crate::unix_clock::now_secs;

/// Messages queued to a peer before it is considered stalled, and dropped.
const SEND_QUEUE: usize = 256;
/// From this many bytes queued to a peer and not yet written, or
/// [`SEND_QUEUE_BUSY_MESSAGES`] messages, the peer's send queue is busy: the node does not
/// handle the peer's next request until the peer has read enough to bring the queue under
/// both (design §2, "Replies wait for the peer to read"). A message the node sends waits
/// behind what is queued, so this is the most that an announcement waits for, with the one
/// reply that took the queue past it: a megabyte is 80 ms at 100 Mbit/s and 0.8 s at
/// 10 Mbit/s. Bitcoin Core stops at the same size.
const SEND_QUEUE_BUSY_BYTES: usize = 1 << 20;
const SEND_QUEUE_BUSY_MESSAGES: usize = 64;
/// Control messages from a peer that wait for its send queue not to be busy, at most this many,
/// holding at most [`BACKLOG_BYTES`] on the wire (a single message may exceed them when it is
/// alone). A peer that is further ahead of what it reads is dropped. An honest peer asks for
/// no more than a sync pass names, which is a few hundred requests of about a kilobyte.
const BACKLOG_MESSAGES: usize = 4096;
const BACKLOG_BYTES: usize = 8 << 20;
/// Events kept for a slow subscriber before it starts missing some.
const EVENT_QUEUE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    /// Where to accept peers; `None` for a dial-only node.
    pub listen: Option<SocketAddr>,
    pub network: NetworkId,
    pub peer_manager: PeerManagerConfig,
    pub dial_timeout: Duration,
    /// How long an accepted connection has to send its preamble.
    pub preamble_timeout: Duration,
    /// How often the node's clock ticks and free outbound slots are refilled.
    pub tick_interval: Duration,
}

impl ServiceConfig {
    /// Listens on `listen` with default limits.
    pub fn new(network: NetworkId, listen: Option<SocketAddr>) -> Self {
        Self {
            listen,
            network,
            peer_manager: PeerManagerConfig::default(),
            dial_timeout: Duration::from_secs(5),
            preamble_timeout: Duration::from_secs(5),
            tick_interval: Duration::from_secs(1),
        }
    }
}

/// What the node reports to the process around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeEvent {
    HeadChanged(ChainHead),
    PeerConnected {
        peer: PeerId,
        addr: SocketAddr,
        direction: Direction,
    },
    PeerDisconnected {
        peer: PeerId,
        addr: SocketAddr,
    },
}

/// The record and policy state of an account at one head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountAtHead {
    pub head: ChainHead,
    pub record: AccountRecord,
    /// Policy and watcher state in force at the head, including any pending change.
    pub policy_state: PolicyStateAtHead,
}

/// The head and its header from one snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadWithHeader {
    pub head: ChainHead,
    pub header: BlockHeader,
}

/// A transaction's canonical inclusion and delayed status at one head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxStatus {
    pub head: ChainHead,
    pub inclusion: Option<TxInclusion>,
    /// For an included transaction, where the transfer it requested stands
    /// ([`Node::delayed_status`]); `Ok(None)` for one that requested no delayed transfer, and
    /// for a transaction no block of the current chain includes.
    pub delayed: Result<Option<DelayedStatus>, DelayedStatusError>,
}

/// Which stored block a read is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockSelector {
    /// The head.
    Head,
    /// The block with this hash, on the current chain or off it.
    Hash(BlockHash),
    /// The current chain's block at this height.
    Height(Height),
}

/// What a read of a stored block asks for beside its header and transaction list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockParts {
    /// The bodies of its transactions.
    pub bodies: bool,
    /// Return encoded bodies without reading transfer status unless decoded bodies are requested.
    pub raw: bool,
    /// The list of its releases.
    pub releases: bool,
}

/// A stored block: its header and transaction list, and its transactions' bodies and its
/// list of releases when they were asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockContents {
    pub hash: BlockHash,
    pub stored: StoredHeader,
    /// The block's transaction list: each hash with the public keys of the copy the block holds.
    pub tx_list: Vec<TxListEntry>,
    /// Keep a slot for every transaction even if some bodies are unavailable.
    pub bodies: Option<Vec<Option<BlockBody>>>,
    /// Each transfer examined in queue order, with its hash and local effect. Only final
    /// outcomes appear in the RPC (ACCOUNT_TX_DESIGN.md §4.4). Absent off chain or when unrequested.
    pub releases: Option<Vec<ReleaseListEntry>>,
}

impl BlockContents {
    fn read(
        chain: &ChainIndex,
        storage: &impl Storage,
        selector: BlockSelector,
        parts: BlockParts,
    ) -> Result<Option<Self>, BlockReadError> {
        let hash = match selector {
            BlockSelector::Head => chain.head().hash,
            BlockSelector::Hash(hash) => hash,
            BlockSelector::Height(height) => {
                let Some(hash) = chain.main_chain_at(height) else {
                    return Ok(None);
                };
                hash
            }
        };
        let Some(&stored) = chain.get(hash) else {
            return Ok(None);
        };
        let tx_list = storage
            .block_txs(hash)
            .ok_or(BlockReadError::MissingTxList(hash))?;
        let read_chain_state = (parts.bodies || parts.releases) && chain.is_on_main_chain(hash);
        let releases = if !parts.releases || !read_chain_state {
            None
        } else if stored.height == Height::GENESIS {
            // Genesis has no release phase. Its header commits to the empty list.
            Some(Vec::new())
        } else {
            Some(
                storage
                    .block_releases(hash)
                    .ok_or(BlockReadError::MissingReleaseList(hash))?,
            )
        };
        let bodies = (parts.bodies || parts.raw).then(|| {
            storage.block_bodies(
                &listed_tx_hashes(&tx_list),
                (parts.bodies && read_chain_state).then_some(hash),
            )
        });
        Ok(Some(Self {
            hash,
            stored,
            tx_list,
            bodies,
            releases,
        }))
    }
}

/// A failed read of a known block or a stopped node service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReadError {
    ServiceStopped,
    /// Every stored header has a transaction list, even on a side chain.
    MissingTxList(BlockHash),
    /// Connecting a block above genesis stores its release list. Disconnecting it deletes the list.
    MissingReleaseList(BlockHash),
}

impl fmt::Display for BlockReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServiceStopped => ServiceStopped.fmt(formatter),
            Self::MissingTxList(hash) => {
                write!(formatter, "block 0x{hash} has no stored transaction list")
            }
            Self::MissingReleaseList(hash) => write!(
                formatter,
                "block 0x{hash} of the current chain has no stored list of releases"
            ),
        }
    }
}

impl std::error::Error for BlockReadError {}

/// Whether the node has caught up with its peers, for a health check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncState {
    pub head_height: Height,
    /// Whether no header sync or block download from a peer is under way
    /// ([`Node::is_synced`]): what a producer waits for before it produces.
    pub synced: bool,
    /// Whether the head is the best block the node stores
    /// ([`Node::head_is_best_stored_block`]). Startup runs fork choice before serving requests.
    pub head_is_best_stored_block: bool,
    /// Whether at least one connected peer has opted into transaction relay.
    pub has_pool_peer: bool,
    pub num_peers: usize,
}

/// The service stopped, so the handle's request could not be served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceStopped;

impl fmt::Display for ServiceStopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "the node service stopped")
    }
}

impl std::error::Error for ServiceStopped {}

/// A warning for an unreachable static peer is repeated every this many failed dials.
const STATIC_PEER_WARN_EVERY: u32 = 12;

enum Command {
    SubmitTransaction(Box<Transaction>, oneshot::Sender<SubmitOutcome>),
    SubmitTransactionTo(Box<Transaction>, PeerId, oneshot::Sender<SubmitOutcome>),
    OutcomeBeforeAuthorization(Box<Transaction>, oneshot::Sender<Option<SubmitOutcome>>),
    PoolPeers(oneshot::Sender<Vec<(PeerId, SocketAddr)>>),
    RemoveStaticPeer(SocketAddr),
    RebroadcastTransaction(TxHash, oneshot::Sender<bool>),
    CandidateFor(
        Address,
        oneshot::Sender<Result<AddressCandidate, CandidateRefusal>>,
    ),
    AuxProofSubmitted(
        BlockHash,
        Vec<u8>,
        oneshot::Sender<Result<BlockHash, AuxProofRefusal>>,
    ),
    AuxPow(BlockHash, oneshot::Sender<Option<AuxPow>>),
    AddCandidate(SocketAddr),
    AddStaticPeer(SocketAddr),
    Head(oneshot::Sender<ChainHead>),
    Forks(Option<ForkRange>, oneshot::Sender<Forks>),
    Metrics(oneshot::Sender<NodeMetrics>),
    NumPeers(oneshot::Sender<usize>),
    PeerCounts(oneshot::Sender<PeerCounts>),
    HasTx(TxHash, oneshot::Sender<bool>),
    Account(Address, oneshot::Sender<AccountRecord>),
    AccountAtHead(Address, oneshot::Sender<AccountAtHead>),
    HeadWithHeader(oneshot::Sender<Option<HeadWithHeader>>),
    TxStatus(TxHash, oneshot::Sender<TxStatus>),
    TxStatuses(Vec<TxHash>, oneshot::Sender<Vec<TxStatus>>),
    BlockContents(
        BlockSelector,
        BlockParts,
        oneshot::Sender<Result<Option<BlockContents>, BlockReadError>>,
    ),
    SyncState(oneshot::Sender<SyncState>),
    Template(oneshot::Sender<Option<Arc<SharedTemplate>>>),
    Header(BlockHash, oneshot::Sender<Option<StoredHeader>>),
    IsOwnBlock(BlockHash, oneshot::Sender<bool>),
    PoolSize(oneshot::Sender<usize>),
    MainChainAt(Height, oneshot::Sender<Option<BlockHash>>),
    BlockTransactions(BlockHash, oneshot::Sender<Option<Vec<Transaction>>>),
    BlockSignerKeys(BlockHash, oneshot::Sender<Option<Vec<SignerKeys>>>),
    SetProofVerifier(Box<dyn ProofVerifier + Send + Sync>),
    ProvenHead(oneshot::Sender<ProvenHead>),
    ChainProof(oneshot::Sender<Option<ChainProof>>),
    ProvenEndProof(oneshot::Sender<ProvenEndProof>),
    RewindProvenChain(oneshot::Sender<ProvenHead>),
    ExtendProvenChain(
        BlockHash,
        Box<RangeListing>,
        oneshot::Sender<Result<(), ExtendProvenChainError>>,
    ),
    Shutdown,
}

/// A handle to a running service; cheap to clone.
#[derive(Clone)]
pub struct NodeHandle {
    admission_rules: AdmissionRules,
    commands: mpsc::Sender<Command>,
    events: broadcast::Sender<NodeEvent>,
    local_addr: Option<SocketAddr>,
    message_stats: Arc<MessageStats>,
    proof_check_stats: Arc<ProofCheckStats>,
}

impl NodeHandle {
    /// The bid bounds and enabled signature schemes at service startup.
    pub const fn admission_rules(&self) -> AdmissionRules {
        self.admission_rules
    }

    /// The authorization proofs the service verified for its node since it started, and the
    /// time that took.
    pub fn proof_check_counts(&self) -> ProofCheckCounts {
        self.proof_check_stats.snapshot()
    }

    /// What the service's connections carried and what handling it cost since it started, at
    /// each kind's [`Message::kind`].
    pub fn message_stats(&self) -> [MessageKindStats; NUM_MESSAGE_KINDS] {
        self.message_stats.snapshot()
    }

    /// The address peers can dial, if the service listens.
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Events from now on. A subscriber that falls behind misses the oldest events.
    pub fn subscribe(&self) -> broadcast::Receiver<NodeEvent> {
        self.events.subscribe()
    }

    async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, ServiceStopped> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(make(reply_tx))
            .await
            .map_err(|_| ServiceStopped)?;
        reply_rx.await.map_err(|_| ServiceStopped)
    }

    async fn tell(&self, command: Command) -> Result<(), ServiceStopped> {
        self.commands
            .send(command)
            .await
            .map_err(|_| ServiceStopped)
    }

    /// Hands the node a transaction locally (a wallet's entry point): verified and placed
    /// like one fetched from a peer, and announced if it enters the pool.
    pub async fn submit_transaction(
        &self,
        transaction: Transaction,
    ) -> Result<SubmitOutcome, ServiceStopped> {
        self.ask(|reply| Command::SubmitTransaction(Box::new(transaction), reply))
            .await
    }

    /// Returns the submission outcome or `None` if the caller must verify the authorization.
    pub async fn outcome_before_authorization(
        &self,
        transaction: Transaction,
    ) -> Result<Option<SubmitOutcome>, ServiceStopped> {
        self.ask(|reply| Command::OutcomeBeforeAuthorization(Box::new(transaction), reply))
            .await
    }

    /// Hands the node a transaction to announce to `peer` alone; see
    /// [`Node::submit_transaction_to`].
    pub async fn submit_transaction_to(
        &self,
        transaction: Transaction,
        peer: PeerId,
    ) -> Result<SubmitOutcome, ServiceStopped> {
        self.ask(|reply| Command::SubmitTransactionTo(Box::new(transaction), peer, reply))
            .await
    }

    /// The connected peers that keep a pool, with their addresses, in address order.
    pub async fn pool_peers(&self) -> Result<Vec<(PeerId, SocketAddr)>, ServiceStopped> {
        self.ask(Command::PoolPeers).await
    }

    /// Announces a transaction of this node's pool to every pool peer again; `false` if it is
    /// not in the pool. For the transaction's originator when it is not included after a while.
    pub async fn rebroadcast_transaction(&self, tx_hash: TxHash) -> Result<bool, ServiceStopped> {
        self.ask(|reply| Command::RebroadcastTransaction(tx_hash, reply))
            .await
    }

    /// The block candidate that pays `reward_address`, for a caller that mines it: the
    /// node's side of `createauxblock` (design §6.8, [`Node::candidate_for`]). The service
    /// logs a warning when the candidate took the place of the oldest one at the cap.
    pub async fn candidate_for(
        &self,
        reward_address: Address,
    ) -> Result<Result<AddressCandidate, CandidateRefusal>, ServiceStopped> {
        self.ask(|reply| Command::CandidateFor(reward_address, reply))
            .await
    }

    /// Reports a proof of work for the candidate `block_hash` that [`Self::candidate_for`]
    /// answered with, in the bytes pool software sends it: the node's side of
    /// `submitauxblock` (design §6.8, [`Node::aux_proof_submitted`]). Returns the hash of
    /// the block the proof made, which is then the head.
    pub async fn aux_proof_submitted(
        &self,
        block_hash: BlockHash,
        aux_pow_bytes: Vec<u8>,
    ) -> Result<Result<BlockHash, AuxProofRefusal>, ServiceStopped> {
        self.ask(|reply| Command::AuxProofSubmitted(block_hash, aux_pow_bytes, reply))
            .await
    }

    /// The AuxPoW a stored block came with; `None` for genesis and for a block not stored.
    pub async fn aux_pow(&self, block_hash: BlockHash) -> Result<Option<AuxPow>, ServiceStopped> {
        self.ask(|reply| Command::AuxPow(block_hash, reply)).await
    }

    /// Offers an address to dial, e.g. a bootnode or a discovered peer.
    pub async fn add_candidate(&self, addr: SocketAddr) -> Result<(), ServiceStopped> {
        self.tell(Command::AddCandidate(addr)).await
    }

    /// Names a peer the operator configured. Unlike a discovered address, it is dialed again
    /// every few seconds for as long as it is not connected, so the order in which the
    /// processes of a network start does not matter.
    pub async fn add_static_peer(&self, addr: SocketAddr) -> Result<(), ServiceStopped> {
        self.tell(Command::AddStaticPeer(addr)).await
    }

    /// Takes back [`Self::add_static_peer`], e.g. when the peer's name resolves to another
    /// address now.
    pub async fn remove_static_peer(&self, addr: SocketAddr) -> Result<(), ServiceStopped> {
        self.tell(Command::RemoveStaticPeer(addr)).await
    }

    pub async fn head(&self) -> Result<ChainHead, ServiceStopped> {
        self.ask(Command::Head).await
    }

    pub async fn metrics(&self) -> Result<NodeMetrics, ServiceStopped> {
        self.ask(Command::Metrics).await
    }

    pub async fn num_peers(&self) -> Result<usize, ServiceStopped> {
        self.ask(Command::NumPeers).await
    }

    /// The connected peers by who opened the connection, both counts of one moment.
    pub async fn peer_counts(&self) -> Result<PeerCounts, ServiceStopped> {
        self.ask(Command::PeerCounts).await
    }

    /// Whether the node holds the transaction in the pool, in a stored block or
    /// for a pending block.
    pub async fn has_tx(&self, tx_hash: TxHash) -> Result<bool, ServiceStopped> {
        self.ask(|reply| Command::HasTx(tx_hash, reply)).await
    }

    /// The account's balance and nonce at the head.
    pub async fn account(&self, address: Address) -> Result<AccountRecord, ServiceStopped> {
        self.ask(|reply| Command::Account(address, reply)).await
    }

    /// The account's record and policy state at one head.
    pub async fn account_at_head(&self, address: Address) -> Result<AccountAtHead, ServiceStopped> {
        self.ask(|reply| Command::AccountAtHead(address, reply))
            .await
    }

    /// The head and its header; `None` only if the head's header
    /// is missing from the node's index, which a sound node never has.
    pub async fn head_with_header(&self) -> Result<Option<HeadWithHeader>, ServiceStopped> {
        self.ask(Command::HeadWithHeader).await
    }

    /// Current and competing blocks in the inclusive range, or the latest window for `None`.
    pub async fn forks(&self, range: Option<ForkRange>) -> Result<Forks, ServiceStopped> {
        self.ask(|reply| Command::Forks(range, reply)).await
    }

    /// The canonical inclusion and delayed status at one head.
    pub async fn tx_status(&self, tx_hash: TxHash) -> Result<TxStatus, ServiceStopped> {
        self.ask(|reply| Command::TxStatus(tx_hash, reply)).await
    }

    /// Canonical inclusion and delayed status at one head, in the order of `tx_hashes`.
    pub async fn tx_statuses(
        &self,
        tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<TxStatus>, ServiceStopped> {
        self.ask(|reply| Command::TxStatuses(tx_hashes, reply))
            .await
    }

    /// Returns the selected block with the requested parts, or `None` for an unknown block.
    /// A missing required list in a known block is a read error.
    pub async fn block_contents(
        &self,
        selector: BlockSelector,
        parts: BlockParts,
    ) -> Result<Option<BlockContents>, BlockReadError> {
        self.ask(|reply| Command::BlockContents(selector, parts, reply))
            .await
            .map_err(|_| BlockReadError::ServiceStopped)?
    }

    /// Whether the node has caught up with its peers, and how many it has.
    pub async fn sync_state(&self) -> Result<SyncState, ServiceStopped> {
        self.ask(Command::SyncState).await
    }

    /// Requests the current template, refreshing it if due: a mining call, which starts
    /// production on a node that has none. Returns `None` while the node has no template: it
    /// produces no blocks, or it is still syncing.
    pub async fn template(&self) -> Result<Option<Arc<SharedTemplate>>, ServiceStopped> {
        self.ask(Command::Template).await
    }

    /// A stored block's header; `None` for an unknown or still pending block.
    pub async fn header(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<StoredHeader>, ServiceStopped> {
        self.ask(|reply| Command::Header(block_hash, reply)).await
    }

    /// Whether the node stored `block_hash` from a proof handed in to it since it started
    /// ([`Node::is_own_block`]).
    pub async fn is_own_block(&self, block_hash: BlockHash) -> Result<bool, ServiceStopped> {
        self.ask(|reply| Command::IsOwnBlock(block_hash, reply))
            .await
    }

    /// Transactions in the pool: valid on the head's state, one per sender.
    pub async fn pool_size(&self) -> Result<usize, ServiceStopped> {
        self.ask(Command::PoolSize).await
    }

    /// The hash of the current chain's block at `height`; `None` above the head.
    pub async fn main_chain_at(&self, height: Height) -> Result<Option<BlockHash>, ServiceStopped> {
        self.ask(|reply| Command::MainChainAt(height, reply)).await
    }

    /// A stored block's transactions, in block order, each the copy its entry in the block's
    /// list names, with its authorization ([`Storage::block_copies`]); `None` for a block not
    /// stored, or one of whose transactions the node holds no such copy: a row may hold the
    /// body alone (design §8.7), or a copy signed by other keys (item 35). In the latter
    /// case a read on the current chain requests the listed copy. Poll again for the result.
    pub async fn block_transactions(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<Vec<Transaction>>, ServiceStopped> {
        self.ask(|reply| Command::BlockTransactions(block_hash, reply))
            .await
    }

    /// The keys that signed each transaction of a block of the current chain, in block order,
    /// as bits under the policies in force at the transaction's point in the block (design
    /// §8.2): what a prover makes the block's records of. `None` for a block that is not on
    /// the current chain.
    pub async fn block_signer_keys(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<Vec<SignerKeys>>, ServiceStopped> {
        self.ask(|reply| Command::BlockSignerKeys(block_hash, reply))
            .await
    }

    /// Gives the node the verifier of its network's proof format (design §8.8). Until then it
    /// extends its proven chain by no listing. The service verifies each proof on a thread
    /// of its own, so the verifier is shared between threads.
    pub async fn set_proof_verifier(
        &self,
        verifier: Box<dyn ProofVerifier + Send + Sync>,
    ) -> Result<(), ServiceStopped> {
        self.tell(Command::SetProofVerifier(verifier)).await
    }

    /// Where the node's proven chain ends, and how much of it lies past its last checkpoint
    /// (design §8.4).
    pub async fn proven_head(&self) -> Result<ProvenHead, ServiceStopped> {
        self.ask(Command::ProvenHead).await
    }

    /// The node's latest chain proof, if it holds one (design §8.4): its bytes included,
    /// about 1.2 MB under the standard format, so not for a caller that polls.
    pub async fn chain_proof(&self) -> Result<Option<ChainProof>, ServiceStopped> {
        self.ask(Command::ChainProof).await
    }

    /// What the node holds where its proven chain ends ([`Node::proven_end_proof`]): the
    /// chain proof a prover folds its next range onto, or why there is none.
    pub async fn proven_end_proof(&self) -> Result<ProvenEndProof, ServiceStopped> {
        self.ask(Command::ProvenEndProof).await
    }

    /// Takes the node's proven chain back to its last checkpoint
    /// ([`Node::rewind_proven_chain_to_last_checkpoint`]), and returns where it then ends: for
    /// a prover that holds no chain proof at the proven chain's end.
    pub async fn rewind_proven_chain_to_last_checkpoint(
        &self,
    ) -> Result<ProvenHead, ServiceStopped> {
        self.ask(Command::RewindProvenChain).await
    }

    /// Extends the node's proven chain by `listing`, whose first range starts after the block
    /// `after` (design §8.4): a prover's entry point. The node verifies the listing as it
    /// would a peer's ([`Node::begin_extend_proven_chain`]): the proof on a thread of its
    /// own, while the service goes on, and this returns once the verdict is in.
    pub async fn extend_proven_chain(
        &self,
        after: BlockHash,
        listing: RangeListing,
    ) -> Result<Result<(), ExtendProvenChainError>, ServiceStopped> {
        self.ask(|reply| Command::ExtendProvenChain(after, Box::new(listing), reply))
            .await
    }

    /// Stops the service; peers are dropped.
    pub async fn shutdown(&self) -> Result<(), ServiceStopped> {
        self.tell(Command::Shutdown).await
    }
}

enum Inbound {
    /// A message a peer sent. A control message comes with what its gate waits for before it
    /// passes the peer's next one: the service drops it once it has handled the message and
    /// queued what the node sends in answer.
    Message(PeerId, Box<Message>, Option<OwnedSemaphorePermit>),
    Gone(PeerId),
}

/// What a peer's reader hands its gate.
enum Backlogged {
    /// A control message and the bytes its frame took on the wire. Boxed: a message that
    /// carries a header is far larger than the other variant.
    Message(Box<Message>, usize),
    /// The connection ended, for its reader or for its writer. The gate reports it once it
    /// has passed on the messages before.
    Closed,
}

/// What waits between a peer's reader and its gate: the count and the wire bytes of the control
/// messages, which the reader adds and the gate takes off.
#[derive(Debug, Default)]
struct Backlog {
    num_messages: AtomicUsize,
    num_bytes: AtomicUsize,
}

impl Backlog {
    /// Counts a message in, unless the backlog is over its limits with others in it.
    fn try_add(&self, wire_bytes: usize) -> bool {
        let num_messages = self.num_messages.load(Ordering::Relaxed);
        let num_bytes = self.num_bytes.load(Ordering::Relaxed);
        if num_messages > 0
            && (num_messages >= BACKLOG_MESSAGES || num_bytes + wire_bytes > BACKLOG_BYTES)
        {
            return false;
        }
        self.num_messages.fetch_add(1, Ordering::Relaxed);
        self.num_bytes.fetch_add(wire_bytes, Ordering::Relaxed);
        true
    }

    fn remove(&self, wire_bytes: usize) {
        self.num_messages.fetch_sub(1, Ordering::Relaxed);
        self.num_bytes.fetch_sub(wire_bytes, Ordering::Relaxed);
    }
}

/// A message in a peer's send queue.
struct Outgoing {
    /// The message's [`Message::kind`].
    kind: usize,
    /// The message's frame, as it goes on the wire.
    frame: Vec<u8>,
    queued_at: Instant,
}

impl Outgoing {
    fn new(message: &Message) -> Self {
        Self {
            kind: message.kind(),
            frame: encode_frame(message),
            queued_at: Instant::now(),
        }
    }
}

/// What is queued to a peer and not yet written, the message being written included: the
/// count and the wire bytes, which the service adds and the peer's writer takes off.
#[derive(Debug, Default)]
struct SendLoad {
    num_messages: AtomicUsize,
    num_bytes: AtomicUsize,
    /// The connection ended, for its reader or for its writer: nobody waits for the queue any
    /// more.
    ended: AtomicBool,
    /// Told each time the writer takes a message off, and when the connection ends.
    lighter: Notify,
}

impl SendLoad {
    fn add(&self, wire_bytes: usize) {
        self.num_messages.fetch_add(1, Ordering::Relaxed);
        self.num_bytes.fetch_add(wire_bytes, Ordering::Relaxed);
    }

    fn remove(&self, wire_bytes: usize) {
        self.num_messages.fetch_sub(1, Ordering::Relaxed);
        self.num_bytes.fetch_sub(wire_bytes, Ordering::Relaxed);
        self.lighter.notify_one();
    }

    /// Whether the queue is at one of its limits, [`SEND_QUEUE_BUSY_BYTES`] or
    /// [`SEND_QUEUE_BUSY_MESSAGES`].
    fn is_busy(&self) -> bool {
        self.num_bytes.load(Ordering::Relaxed) >= SEND_QUEUE_BUSY_BYTES
            || self.num_messages.load(Ordering::Relaxed) >= SEND_QUEUE_BUSY_MESSAGES
    }

    /// The connection ended: a wait for the queue ends too.
    fn end(&self) {
        self.ended.store(true, Ordering::Relaxed);
        self.lighter.notify_one();
    }

    /// The writer ended and what was queued will not be written: it no longer counts. What the
    /// node queues from here on is counted, and not written either, so the queue turns busy
    /// again after as much as it ever holds.
    fn forget_queued(&self) {
        self.num_messages.store(0, Ordering::Relaxed);
        self.num_bytes.store(0, Ordering::Relaxed);
    }

    /// Waits for the queue not to be busy. Returns `false` if the connection ended first, or
    /// has ended already, with the queue busy: a peer that is gone does not read it down. For
    /// one waiter, the peer's gate: `notify_one` keeps a wake-up that comes between the check
    /// and the wait.
    async fn wait_for_room(&self) -> bool {
        loop {
            if !self.is_busy() {
                return true;
            }
            if self.ended.load(Ordering::Relaxed) {
                return false;
            }
            self.lighter.notified().await;
        }
    }
}

enum LinkEvent {
    /// A peer whose connection is established and authenticated.
    Ready(PeerLink),
    DialFailed {
        addr: SocketAddr,
        failures: u32,
    },
    InboundFailed {
        addr: SocketAddr,
    },
}

struct ConnectedPeer {
    addr: SocketAddr,
    send_queue: mpsc::Sender<Outgoing>,
    send_load: Arc<SendLoad>,
    tasks: Vec<JoinHandle<()>>,
}

impl ConnectedPeer {
    /// Queues `message` to the peer. Returns `false` if its send queue is full: the peer is
    /// stalled. A queue whose writer ended on a failed write takes nothing and is not stalled:
    /// the peer's gate reports the end, after the messages already read from the peer.
    fn queue(&self, message: &Message) -> bool {
        let outgoing = Outgoing::new(message);
        // Counted before it is queued: the writer takes it off once written.
        self.send_load.add(outgoing.frame.len());
        !matches!(
            self.send_queue.try_send(outgoing),
            Err(mpsc::error::TrySendError::Full(_))
        )
    }

    fn close(self) {
        for task in self.tasks {
            task.abort();
        }
    }
}

/// Starts the service around `node`; returns its handle and the task running it.
pub async fn start<S, R, A>(
    node: Node<S, R>,
    config: ServiceConfig,
    authenticator: A,
) -> io::Result<(NodeHandle, JoinHandle<()>)>
where
    S: Storage + Send + 'static,
    R: ConsensusRules + Send + 'static,
    A: SessionAuthenticator,
{
    let listener = match config.listen {
        Some(listen) => Some(TcpListener::bind(listen).await?),
        None => None,
    };
    let local_addr = listener.as_ref().map(TcpListener::local_addr).transpose()?;
    let (commands_tx, commands_rx) = mpsc::channel(64);
    let (events_tx, _) = broadcast::channel(EVENT_QUEUE);
    let (inbound_tx, inbound_rx) = mpsc::channel(1024);
    let (links_tx, links_rx) = mpsc::channel(64);
    let message_stats = Arc::new(MessageStats::default());
    let proof_check_stats = Arc::new(ProofCheckStats::default());
    // The node loaded its bans from storage; the manager, which chooses whom to dial and whom
    // to let in, starts with none and hears of a ban only when it is made.
    let mut manager = PeerManager::new(config.peer_manager);
    for (ip, until) in node.active_bans(now_secs()) {
        manager.ban(ip, until);
    }
    let admission_rules = node.admission_rules();
    let service = Service {
        node,
        config,
        manager,
        authenticator: Arc::new(authenticator),
        next_peer_id: 1,
        peers: HashMap::new(),
        inbound_tx,
        inbound_rx,
        commands_rx,
        events: events_tx.clone(),
        links_tx,
        links_rx,
        listener,
        message_stats: Arc::clone(&message_stats),
        delayed_tx_requests: BinaryHeap::new(),
        proof_check_stats: Arc::clone(&proof_check_stats),
        proof_checks: JoinSet::new(),
        listing_replies: HashMap::new(),
    };
    let task = tokio::spawn(service.run());
    Ok((
        NodeHandle {
            admission_rules,
            commands: commands_tx,
            events: events_tx,
            local_addr,
            message_stats,
            proof_check_stats,
        },
        task,
    ))
}

struct Service<S, R, A> {
    node: Node<S, R>,
    config: ServiceConfig,
    manager: PeerManager,
    authenticator: Arc<A>,
    next_peer_id: u64,
    peers: HashMap<PeerId, ConnectedPeer>,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    commands_rx: mpsc::Receiver<Command>,
    events: broadcast::Sender<NodeEvent>,
    links_tx: mpsc::Sender<LinkEvent>,
    links_rx: mpsc::Receiver<LinkEvent>,
    listener: Option<TcpListener>,
    message_stats: Arc<MessageStats>,
    /// The node's batches of delayed transaction requests, each with the time its delay ends,
    /// the earliest first.
    delayed_tx_requests: BinaryHeap<Reverse<(tokio::time::Instant, u64)>>,
    proof_check_stats: Arc<ProofCheckStats>,
    /// The proofs being verified for the node ([`Action::VerifyProof`]), each on a blocking
    /// thread: verifying one takes about half a second under the standard format (design §8.1),
    /// which the service task does not spend. The node asks for few at a time, so this starts few
    /// threads.
    proof_checks: JoinSet<ProofChecked>,
    /// Who waits for the result of each listing a caller gave ([`Command::ExtendProvenChain`]),
    /// by the check of its proof.
    listing_replies: HashMap<ProofCheckId, oneshot::Sender<Result<(), ExtendProvenChainError>>>,
}

impl<S, R, A> Service<S, R, A>
where
    S: Storage + Send + 'static,
    R: ConsensusRules + Send + 'static,
    A: SessionAuthenticator,
{
    async fn run(mut self) {
        let mut ticker = tokio::time::interval(self.config.tick_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        self.dispatch_actions();
        loop {
            // Held until what the node sends in answer is queued: the peer's gate then looks at
            // the send queue with the answer in it.
            let being_handled = tokio::select! {
                Some(inbound) = self.inbound_rx.recv() => match inbound {
                    Inbound::Message(peer, message, being_handled) => {
                        let kind = message.kind();
                        let started = Instant::now();
                        self.node.handle_message(peer, *message, now_secs());
                        self.message_stats.record_handling(kind, started.elapsed());
                        being_handled
                    }
                    Inbound::Gone(peer) => {
                        self.peer_gone(peer);
                        None
                    }
                },
                Some(command) = self.commands_rx.recv() => {
                    if !self.handle_command(command) {
                        break;
                    }
                    None
                }
                Some(link) = self.links_rx.recv() => {
                    self.handle_link_event(link);
                    None
                }
                (stream, addr) = accept(self.listener.as_ref()) => {
                    self.on_inbound(stream, addr);
                    None
                }
                batch = next_due(&mut self.delayed_tx_requests) => {
                    self.node.delayed_tx_requests_due(batch, now_secs());
                    None
                }
                Some(joined) = self.proof_checks.join_next() => {
                    self.on_proof_checked(joined);
                    None
                }
                _ = ticker.tick() => {
                    let now = now_secs();
                    self.node.tick(now);
                    self.manager.forget_ended_bans(now);
                    self.refill_dials();
                    None
                }
            };
            self.dispatch_actions();
            drop(being_handled);
        }
        for (_, peer) in self.peers.drain() {
            peer.close();
        }
        info!(target: "net::service", "stopped");
    }

    /// The account at `address` as the node holds it now.
    fn account_at_head(&self, address: Address) -> AccountAtHead {
        AccountAtHead {
            head: self.node.head(),
            record: self.node.account(address),
            policy_state: self.node.account_policy_state(address),
        }
    }

    fn tx_status(&self, tx_hash: TxHash) -> TxStatus {
        let inclusion = self.node.tx_inclusion(tx_hash);
        let delayed = if inclusion.is_some() {
            self.node.delayed_status(tx_hash)
        } else {
            Ok(None)
        };
        TxStatus {
            head: self.node.head(),
            inclusion,
            delayed,
        }
    }

    /// Returns `false` on shutdown.
    fn handle_command(&mut self, command: Command) -> bool {
        let now = now_secs();
        match command {
            Command::SubmitTransaction(transaction, reply) => {
                let _ = reply.send(self.node.submit_transaction(*transaction, now));
            }
            Command::OutcomeBeforeAuthorization(transaction, reply) => {
                let _ = reply.send(self.node.outcome_before_authorization(&transaction));
            }
            Command::SubmitTransactionTo(transaction, peer, reply) => {
                let _ = reply.send(self.node.submit_transaction_to(*transaction, peer, now));
            }
            Command::PoolPeers(reply) => {
                let mut peers: Vec<(PeerId, SocketAddr)> = self
                    .node
                    .pool_peer_ids()
                    .into_iter()
                    .filter_map(|peer| Some((peer, self.peers.get(&peer)?.addr)))
                    .collect();
                peers.sort_by_key(|(_, addr)| *addr);
                let _ = reply.send(peers);
            }
            Command::RemoveStaticPeer(addr) => self.manager.remove_static_peer(addr),
            Command::RebroadcastTransaction(tx_hash, reply) => {
                let _ = reply.send(self.node.rebroadcast_transaction(tx_hash));
            }
            Command::CandidateFor(reward_address, reply) => {
                let candidate = self.node.candidate_for(reward_address, now);
                if let Ok(AddressCandidate {
                    forgotten: Some(forgotten),
                    ..
                }) = candidate
                {
                    // No honest use reaches the cap (design §6.8): a proof for the
                    // forgotten candidate would now be refused.
                    warn!(
                        target: "net::service",
                        %forgotten,
                        "the candidates made for reward addresses are at their cap: the oldest was forgotten"
                    );
                }
                let _ = reply.send(candidate);
            }
            Command::AuxProofSubmitted(block_hash, aux_pow_bytes, reply) => {
                let _ = reply.send(
                    self.node
                        .aux_proof_submitted(block_hash, &aux_pow_bytes, now),
                );
            }
            Command::AuxPow(block_hash, reply) => {
                let _ = reply.send(self.node.storage().aux_pow(block_hash));
            }
            Command::AddCandidate(addr) => {
                self.manager.add_candidate(addr, now);
                self.refill_dials();
            }
            Command::AddStaticPeer(addr) => {
                self.manager.add_static_peer(addr);
                self.refill_dials();
            }
            Command::Head(reply) => {
                let _ = reply.send(self.node.head());
            }
            Command::Metrics(reply) => {
                let _ = reply.send(self.node.metrics());
            }
            Command::NumPeers(reply) => {
                let _ = reply.send(self.node.num_peers());
            }
            Command::PeerCounts(reply) => {
                let _ = reply.send(self.node.peer_counts());
            }
            Command::HasTx(tx_hash, reply) => {
                let _ = reply.send(self.node.is_stored_or_held(tx_hash));
            }
            Command::Account(address, reply) => {
                let _ = reply.send(self.node.account(address));
            }
            Command::AccountAtHead(address, reply) => {
                let _ = reply.send(self.account_at_head(address));
            }
            Command::HeadWithHeader(reply) => {
                let head = self.node.head();
                let _ = reply.send(
                    self.node
                        .chain()
                        .get(head.hash)
                        .map(|stored| HeadWithHeader {
                            head,
                            header: stored.header,
                        }),
                );
            }
            Command::Forks(range, reply) => {
                let _ = reply.send(self.node.chain().forks(range));
            }
            Command::TxStatus(tx_hash, reply) => {
                let _ = reply.send(self.tx_status(tx_hash));
            }
            Command::TxStatuses(tx_hashes, reply) => {
                let statuses = tx_hashes
                    .into_iter()
                    .map(|tx_hash| self.tx_status(tx_hash))
                    .collect();
                let _ = reply.send(statuses);
            }
            Command::BlockContents(selector, parts, reply) => {
                let _ = reply.send(BlockContents::read(
                    self.node.chain(),
                    self.node.storage(),
                    selector,
                    parts,
                ));
            }
            Command::SyncState(reply) => {
                let _ = reply.send(SyncState {
                    head_height: self.node.head().height,
                    synced: self.node.is_synced(),
                    head_is_best_stored_block: self.node.head_is_best_stored_block(),
                    has_pool_peer: self.node.has_pool_peer(),
                    num_peers: self.node.num_peers(),
                });
            }
            Command::Template(reply) => {
                let _ = reply.send(self.node.request_template(now).map(Arc::clone));
            }
            Command::Header(block_hash, reply) => {
                let _ = reply.send(self.node.chain().get(block_hash).copied());
            }
            Command::IsOwnBlock(block_hash, reply) => {
                let _ = reply.send(self.node.is_own_block(block_hash));
            }
            Command::PoolSize(reply) => {
                let _ = reply.send(self.node.pool().len());
            }
            Command::MainChainAt(height, reply) => {
                let _ = reply.send(self.node.chain().main_chain_at(height));
            }
            Command::BlockTransactions(block_hash, reply) => {
                // One read of all of a block's rows, which may be thousands, on the service task.
                let _ = reply.send(self.node.block_transactions(block_hash, now));
            }
            Command::BlockSignerKeys(block_hash, reply) => {
                let _ = reply.send(self.node.storage().block_signer_keys(block_hash));
            }
            Command::SetProofVerifier(verifier) => self.node.set_proof_verifier(verifier),
            Command::ProvenHead(reply) => {
                let _ = reply.send(self.node.proven_head());
            }
            Command::ChainProof(reply) => {
                let _ = reply.send(self.node.storage().chain_proof());
            }
            Command::ProvenEndProof(reply) => {
                let _ = reply.send(self.node.proven_end_proof());
            }
            Command::RewindProvenChain(reply) => {
                self.node.rewind_proven_chain_to_last_checkpoint();
                let _ = reply.send(self.node.proven_head());
            }
            Command::ExtendProvenChain(after, listing, reply) => {
                match self.node.begin_extend_proven_chain(after, &listing) {
                    // The caller is answered with the verdict of the proof.
                    Ok(check) => {
                        self.listing_replies.insert(check, reply);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::Shutdown => return false,
        }
        true
    }

    fn refill_dials(&mut self) {
        let now = now_secs();
        for (addr, failures) in self.manager.next_dials(now) {
            let network = self.config.network;
            let timeout = self.config.dial_timeout;
            let authenticator = Arc::clone(&self.authenticator);
            let links_tx = self.links_tx.clone();
            tokio::spawn(async move {
                let event = match dial(addr, network, timeout).await {
                    Ok(mut link) => match authenticator
                        .authenticate(&mut link.stream, Direction::Outbound)
                        .await
                    {
                        Ok(()) => LinkEvent::Ready(link),
                        Err(error) => {
                            debug!(target: "net::service", %addr, %error, "session authentication failed");
                            LinkEvent::DialFailed {
                                addr,
                                failures: failures + 1,
                            }
                        }
                    },
                    Err(error) => {
                        debug!(target: "net::service", %addr, %error, "dial failed");
                        LinkEvent::DialFailed {
                            addr,
                            failures: failures + 1,
                        }
                    }
                };
                let _ = links_tx.send(event).await;
            });
        }
    }

    /// A connection was accepted. Whether it may stay (its IP is not banned, and the caps on
    /// connections leave room) is decided here, before a byte is read from it; only then does a
    /// task wait for its preamble. The connection holds its place from here on, so the number
    /// of tasks waiting on strangers is bounded by the caps.
    fn on_inbound(&mut self, stream: TcpStream, addr: SocketAddr) {
        let now = now_secs();
        if !self.manager.accept_inbound(addr, now) {
            debug!(target: "net::service", %addr, "inbound refused");
            return;
        }
        if self.node.is_banned(addr.ip(), now) {
            self.manager.disconnected(addr, now);
            return;
        }
        let network = self.config.network;
        let preamble_timeout = self.config.preamble_timeout;
        let authenticator = Arc::clone(&self.authenticator);
        let links_tx = self.links_tx.clone();
        tokio::spawn(async move {
            let event = match accept_peer(stream, addr, network, preamble_timeout).await {
                Ok(mut link) => match authenticator
                    .authenticate(&mut link.stream, Direction::Inbound)
                    .await
                {
                    Ok(()) => LinkEvent::Ready(link),
                    Err(error) => {
                        debug!(target: "net::service", %addr, %error, "session authentication failed");
                        LinkEvent::InboundFailed { addr }
                    }
                },
                Err(error) => {
                    debug!(target: "net::service", %addr, %error, "inbound refused at its preamble");
                    LinkEvent::InboundFailed { addr }
                }
            };
            let _ = links_tx.send(event).await;
        });
    }

    fn handle_link_event(&mut self, event: LinkEvent) {
        let now = now_secs();
        match event {
            LinkEvent::Ready(link) => {
                if link.direction == Direction::Outbound {
                    self.manager.dial_succeeded(link.addr);
                }
                self.register(link);
            }
            LinkEvent::DialFailed { addr, failures } => {
                // Once at the first failure, then once a minute at the static interval.
                if self.manager.is_static_peer(addr)
                    && (failures == 1 || failures % STATIC_PEER_WARN_EVERY == 0)
                {
                    warn!(target: "net::service", %addr, attempts = failures, "configured peer unreachable");
                }
                self.manager.dial_failed(addr, now, failures)
            }
            LinkEvent::InboundFailed { addr } => self.manager.disconnected(addr, now),
        }
    }

    /// Spawns the tasks of an authenticated peer (a reader, a gate and a writer) and tells the
    /// node.
    fn register(&mut self, link: PeerLink) {
        let peer = PeerId(self.next_peer_id);
        self.next_peer_id += 1;
        let (reader, writer) = link.stream.into_split();
        let (send_queue_tx, send_queue_rx) = mpsc::channel(SEND_QUEUE);
        let send_load = Arc::new(SendLoad::default());
        let (backlog_tx, backlog_rx) = mpsc::unbounded_channel();
        let backlog = Arc::new(Backlog::default());
        let tasks = vec![
            tokio::spawn(reader_task(
                peer,
                reader,
                self.inbound_tx.clone(),
                backlog_tx.clone(),
                Arc::clone(&backlog),
                Arc::clone(&send_load),
                Arc::clone(&self.message_stats),
            )),
            tokio::spawn(gate_task(
                peer,
                backlog_rx,
                backlog,
                self.inbound_tx.clone(),
                Arc::clone(&send_load),
            )),
            tokio::spawn(writer_task(
                peer,
                writer,
                send_queue_rx,
                Arc::clone(&send_load),
                backlog_tx,
                Arc::clone(&self.message_stats),
            )),
        ];
        self.peers.insert(
            peer,
            ConnectedPeer {
                addr: link.addr,
                send_queue: send_queue_tx,
                send_load,
                tasks,
            },
        );
        debug!(target: "net::service", %peer, addr = %link.addr, direction = ?link.direction, "connected");
        let _ = self.events.send(NodeEvent::PeerConnected {
            peer,
            addr: link.addr,
            direction: link.direction,
        });
        self.node
            .peer_connected(peer, link.addr.ip(), link.direction, now_secs());
    }

    /// A reader or writer task ended: the connection is gone.
    fn peer_gone(&mut self, peer: PeerId) {
        if self.close_peer(peer) {
            self.node.peer_disconnected(peer, now_secs());
        }
    }

    /// Closes a peer's connections; `false` if it was already closed.
    fn close_peer(&mut self, peer: PeerId) -> bool {
        let Some(connected) = self.peers.remove(&peer) else {
            return false;
        };
        self.manager.disconnected(connected.addr, now_secs());
        let addr = connected.addr;
        connected.close();
        let _ = self.events.send(NodeEvent::PeerDisconnected { peer, addr });
        true
    }

    /// Carries out what the node asked for.
    fn dispatch_actions(&mut self) {
        for action in self.node.drain_actions() {
            match action {
                Action::Send { peer, message } => {
                    let Some(connected) = self.peers.get(&peer) else {
                        continue;
                    };
                    if !connected.queue(&message) {
                        warn!(target: "net::service", %peer, "send queue stalled, dropping peer");
                        self.peer_gone(peer);
                    }
                }
                Action::Disconnect { peer, reason } => {
                    info!(target: "net::service", %peer, ?reason, "disconnecting");
                    self.close_peer(peer);
                }
                Action::Ban { peer, ip, until } => {
                    warn!(target: "net::service", %peer, %ip, until, "banning");
                    self.manager.ban(ip, until);
                    self.close_peer(peer);
                }
                Action::HeadChanged(head) => {
                    let _ = self.events.send(NodeEvent::HeadChanged(head));
                }
                Action::DelayTxRequests {
                    batch,
                    delay_millis,
                } => {
                    let due = tokio::time::Instant::now() + Duration::from_millis(delay_millis);
                    self.delayed_tx_requests.push(Reverse((due, batch)));
                }
                Action::VerifyProof {
                    check,
                    proof,
                    output,
                } => {
                    let verifier = self
                        .node
                        .proof_verifier()
                        .expect("a node asks for a proof to be verified only with a verifier");
                    self.proof_checks.spawn_blocking(move || {
                        let started = Instant::now();
                        let verifies = verifier.verifies(&proof, &output);
                        ProofChecked {
                            check,
                            verifies,
                            elapsed: started.elapsed(),
                        }
                    });
                }
            }
        }
    }

    /// Tells the node the verdict of a proof it asked to have verified, and the caller that
    /// gave the listing, if one did, the listing's result.
    fn on_proof_checked(&mut self, joined: Result<ProofChecked, JoinError>) {
        let ProofChecked {
            check,
            verifies,
            elapsed,
        } = match joined {
            Ok(checked) => checked,
            // A verifier that panics is a bug, here as on any thread: the service stops with
            // it, as it did when it verified on its own task.
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // Only a runtime that is shutting down cancels a blocking task.
            Err(_) => return,
        };
        debug!(target: "net::service", check = check.0, verifies, ?elapsed, "proof verified");
        self.proof_check_stats.record(verifies, elapsed);
        let result = self.node.proof_verified(check, verifies, now_secs());
        if let Some(reply) = self.listing_replies.remove(&check) {
            let result = result.expect("the node returns the result of a listing a caller gave");
            let _ = reply.send(result);
        }
    }
}

/// A proof the node asked to have verified, once it was.
struct ProofChecked {
    check: ProofCheckId,
    verifies: bool,
    /// How long verifying took.
    elapsed: Duration,
}

/// The batch whose delay ends first, once it has ended; pending forever with no batch (so
/// `select!` skips it).
async fn next_due(delayed: &mut BinaryHeap<Reverse<(tokio::time::Instant, u64)>>) -> u64 {
    let Some(Reverse((due, batch))) = delayed.peek().copied() else {
        return std::future::pending().await;
    };
    tokio::time::sleep_until(due).await;
    delayed.pop();
    batch
}

/// `listener.accept()`, or pending forever without a listener (so `select!` skips it).
async fn accept(listener: Option<&TcpListener>) -> (TcpStream, SocketAddr) {
    match listener {
        Some(listener) => accept_stream(listener).await,
        None => std::future::pending().await,
    }
}

/// Reads a peer's messages off its connection.
///
/// A bulk message is a reply, and goes straight to the service. A control message may be a
/// request, which the node handles only while the peer's send queue is not busy (design §2,
/// "Replies wait for the peer to read"): it goes to the peer's [`gate_task`], which waits for
/// that, so this task never does. That matters because the connection is shared: the peer's
/// replies to us arrive on it too, and a reader that waited for our send queue to drain would
/// not read them, while the peer, in the same state, would not read ours: two nodes that each
/// waited for the other's replies would stop.
///
/// When the connection ends it tells the gate, which reports the end after the messages read
/// before it.
async fn reader_task<R: AsyncRead + Unpin>(
    peer: PeerId,
    mut reader: R,
    inbound: mpsc::Sender<Inbound>,
    gate: mpsc::UnboundedSender<Backlogged>,
    backlog: Arc<Backlog>,
    send_load: Arc<SendLoad>,
    message_stats: Arc<MessageStats>,
) {
    loop {
        match read_message(&mut reader).await {
            Ok((message, wire_bytes)) => {
                message_stats.record_received(message.kind(), wire_bytes);
                match message.channel() {
                    Channel::Bulk => {
                        if inbound
                            .send(Inbound::Message(peer, Box::new(message), None))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Channel::Control => {
                        if !backlog.try_add(wire_bytes) {
                            warn!(target: "net::service", %peer, "peer is too far ahead of what it reads, dropping it");
                            let _ = inbound.send(Inbound::Gone(peer)).await;
                            return;
                        }
                        if gate
                            .send(Backlogged::Message(Box::new(message), wire_bytes))
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
            Err(error) => {
                debug!(target: "net::service", %peer, %error, "read ended");
                send_load.end();
                let _ = gate.send(Backlogged::Closed);
                return;
            }
        }
    }
}

/// Passes a peer's control messages to the service in order and one at a time: the next goes
/// once the service has handled the one before, and queued its reply, and the peer's send
/// queue is not busy ([`SendLoad::is_busy`]). So a peer that asks faster than it reads the
/// replies is served as fast as it reads, not dropped; what is queued to it stays near
/// [`SEND_QUEUE_BUSY_BYTES`], whatever it asked for; and its next control message waits here.
///
/// It is also where a connection's end is reported, after the control messages read before
/// it: a peer may send a message and close. Once the connection has ended, a message that
/// finds the send queue busy is not waited for, since a peer that is gone does not read the
/// queue down: the end is reported in its place, and the messages behind it are dropped.
async fn gate_task(
    peer: PeerId,
    mut backlogged: mpsc::UnboundedReceiver<Backlogged>,
    backlog: Arc<Backlog>,
    inbound: mpsc::Sender<Inbound>,
    send_load: Arc<SendLoad>,
) {
    let one_at_a_time = Arc::new(Semaphore::new(1));
    while let Some(item) = backlogged.recv().await {
        match item {
            Backlogged::Message(message, wire_bytes) => {
                let being_handled = Arc::clone(&one_at_a_time)
                    .acquire_owned()
                    .await
                    .expect("this task holds the semaphore and never closes it");
                if !send_load.wait_for_room().await {
                    let _ = inbound.send(Inbound::Gone(peer)).await;
                    return;
                }
                backlog.remove(wire_bytes);
                if inbound
                    .send(Inbound::Message(peer, message, Some(being_handled)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Backlogged::Closed => {
                let _ = inbound.send(Inbound::Gone(peer)).await;
                return;
            }
        }
    }
}

/// Writes a peer's send queue to its connection, each message whole and in the order queued.
///
/// A write that fails ends the connection. The writer tells the gate, and does not report the
/// end itself: the control messages the reader has read are handled first, as they would be
/// had the connection ended for the reader.
async fn writer_task<W: AsyncWrite + Unpin>(
    peer: PeerId,
    mut writer: W,
    mut send_queue: mpsc::Receiver<Outgoing>,
    send_load: Arc<SendLoad>,
    gate: mpsc::UnboundedSender<Backlogged>,
    message_stats: Arc<MessageStats>,
) {
    while let Some(outgoing) = send_queue.recv().await {
        if let Err(error) = writer.write_all(&outgoing.frame).await {
            debug!(target: "net::service", %peer, %error, "write ended");
            send_load.forget_queued();
            send_load.end();
            let _ = gate.send(Backlogged::Closed);
            return;
        }
        send_load.remove(outgoing.frame.len());
        message_stats.record_sent(
            outgoing.kind,
            outgoing.frame.len(),
            outgoing.queued_at.elapsed(),
        );
    }
}

#[cfg(test)]
#[path = "service_test.rs"]
mod service_test;
