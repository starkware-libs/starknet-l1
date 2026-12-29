//! The service loop: runs a [`Node`] on real sockets. It accepts and dials peers through the
//! [`PeerManager`], reads messages into the node, carries out its actions, and exposes the
//! node to the rest of the process through a [`NodeHandle`].

use core::fmt;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_discovery::{
    AddressBook, AddressPolicy, AddressReport, AttemptOutcome, BookKey, NetGroup, PeerAddress,
    SeenAddress, SelectFrom,
};
use starknet_pq_ledger_core::SignatureScheme;
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::chain::{ChainIndex, ForkRange, Forks};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::hash::{Address, BlockHash, TxHash};
use starknet_pq_p2p::message::{Channel, MAX_ADDRESSES_PER_MESSAGE, Message};
use starknet_pq_p2p::node::{
    Action, AddressCandidate, AdmissionRules, AuxProofRefusal, CandidateRefusal, DisconnectReason,
    ExtendProvenChainError, Node, NodeMetrics, PolicyStateAtHead, ProvenEndProof, ProvenHead,
    SubmitOutcome, TxInclusion,
};
use starknet_pq_p2p::peer::{Direction, Peer, PeerCounts};
use starknet_pq_p2p::producer::SharedTemplate;
use starknet_pq_p2p::proof_check::ProofCheckId;
use starknet_pq_p2p::proven_ranges_reply::RangeListing;
use starknet_pq_p2p::release_outcome::ReleaseListEntry;
use starknet_pq_p2p::rules::ConsensusRules;
use starknet_pq_p2p::storage::{AccountRecord, BlockBody, ChainHead, Storage, StoredHeader};
use starknet_pq_p2p::transaction::Transaction;
use starknet_pq_p2p::transfer_status::{DelayedStatus, DelayedStatusError};
use starknet_pq_p2p::tx_list_entry::{TxListEntry, listed_tx_hashes};
use starknet_pq_p2p::units::{ChainId, ConnectionNonce, Height, PeerId, PingNonce};
use starknet_pq_pow::aux_pow::AuxPow;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};
use zeroize::Zeroizing;

use crate::address_answer_cache::AddressAnswerCache;
use crate::address_book_file;
use crate::address_exchange::{
    AddressExchange, RELAYED_ADDRESS_PENALTY_SECS, forward_delay, is_fresh_to_forward,
};
use crate::anchors_file::{self, MAX_ANCHORS};
use crate::connection_summary::{ConnectionKind, ConnectionSummary};
use crate::discovery_stats::{DialKind, DiscoveryCounts, DiscoverySizes, DiscoveryStats};
use crate::encrypted_stream::SessionValue;
use crate::framing::{FrameError, encode_frame, read_message, write_frame};
use crate::inbound_eviction::{EvictionCandidate, select_to_evict};
use crate::message_stats::{MessageKindStats, MessageStats, NUM_MESSAGE_KINDS};
use crate::peer_manager::{OutboundSlot, PeerManager, PeerManagerConfig};
use crate::proof_check_stats::{ProofCheckCounts, ProofCheckStats};
use crate::seed_schedule::{MAX_ADDRESSES_PER_SEED, SeedSchedule, seeded_last_seen};
use crate::stale_tip_watch::{ExtraOutboundCandidate, StaleTipWatch, least_useful_outbound};
use crate::timer_after::timer_after;
use crate::transport::{PeerLink, accept_peer, accept_stream, dial};
use crate::unix_clock::now_secs;
use crate::verification_stats::{
    HandlingSnapshot, SchemeVerification, VerificationStats, num_signatures_verified, sole_scheme,
};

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
/// holding at most [`BACKLOG_BYTES`] of frames (a single message may exceed them when it is
/// alone). A peer that is further ahead of what it reads is dropped. An honest peer asks for
/// no more than a sync pass names, which is a few hundred requests of about a kilobyte.
const BACKLOG_MESSAGES: usize = 4096;
const BACKLOG_BYTES: usize = 8 << 20;
/// Events kept for a slow subscriber before it starts missing some.
const EVENT_QUEUE: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    /// Where to accept peers; `None` for a dial-only node.
    pub listen: Option<SocketAddr>,
    pub chain_id: ChainId,
    pub peer_manager: PeerManagerConfig,
    pub dial_timeout: Duration,
    /// How long an accepted connection has to send its preamble and exchange keys.
    pub accept_timeout: Duration,
    /// How often the node's clock ticks and free outbound slots are refilled.
    pub tick_interval: Duration,
    /// How long after a `Ping` to a peer the next one is sent, once the first is answered.
    pub ping_interval: Duration,
    /// How long a peer has to answer a `Ping` before its connection is closed.
    pub ping_timeout: Duration,
    /// Which addresses of other nodes the node keeps and tells its peers.
    pub address_policy: AddressPolicy,
    /// A mean near that of the waits between two `Addr`s of forwarded addresses to one peer,
    /// which are drawn without floating point and average 4% longer.
    pub address_forward_interval: Duration,
    /// A mean near that of the waits between two announcements of the node's own address to
    /// one peer, which are drawn as those of `address_forward_interval`.
    pub self_announcement_interval: Duration,
    /// A mean near that of the waits between two feeler connections, which are drawn as those
    /// of `address_forward_interval`.
    pub feeler_interval: Duration,
    /// The file the node keeps its address book in over a restart: read when the service
    /// starts, and written every `address_book_save_interval` and when it stops. `None`: the
    /// book starts empty, with a new key, and is stored nowhere.
    pub address_book_file: Option<PathBuf>,
    /// The time between two writes of `address_book_file`.
    pub address_book_save_interval: Duration,
    /// The file the node keeps its anchors in over a restart (design §1.5): the peers it is
    /// connected to for blocks alone when it stops, which it dials first when it starts
    /// again. `None`: the node keeps none.
    pub anchors_file: Option<PathBuf>,
    /// The time between two checks of whether the tip of the node's chain is stale
    /// (design §1.1).
    pub stale_tip_check_interval: Duration,
    /// How many of the node's block intervals the tip stays the same for before it is stale.
    pub stale_tip_block_intervals: u32,
    /// The time between two looks for an outbound connection to close, which a node closes
    /// when more of its slots that carry everything are held than
    /// `peer_manager.max_outbound`, by its connections and by the candidates that wait to
    /// be dialed.
    pub extra_outbound_check_interval: Duration,
    /// How long an outbound connection is open before it can be the one closed as one too
    /// many.
    pub extra_outbound_min_age: Duration,
    /// The node's seeds (design §1.1): `host:port` names it asks the DNS for the addresses
    /// of, when its address book is empty or leads it to too few peers. Each address a name
    /// has, at the name's port, is taken as one of a node.
    pub seeds: Vec<String>,
    /// How long a node whose address book holds an address waits for outbound peers before
    /// it asks its seeds, and between two queries of them.
    pub seed_wait: Duration,
    /// `seed_wait` for a node whose book holds 1,000 addresses or more when it starts.
    pub seed_wait_with_many_addresses: Duration,
}

impl ServiceConfig {
    /// Listens on `listen` with default limits, and keeps the addresses the internet routes.
    pub fn new(chain_id: ChainId, listen: Option<SocketAddr>) -> Self {
        Self {
            listen,
            chain_id,
            peer_manager: PeerManagerConfig::default(),
            dial_timeout: Duration::from_secs(5),
            accept_timeout: Duration::from_secs(5),
            tick_interval: Duration::from_secs(1),
            // Bitcoin Core's: a ping every two minutes, and twenty minutes to answer one.
            ping_interval: Duration::from_secs(2 * 60),
            ping_timeout: Duration::from_secs(20 * 60),
            address_policy: AddressPolicy::Internet,
            // Bitcoin Core's: 30 seconds, a day, and two minutes.
            address_forward_interval: Duration::from_secs(30),
            self_announcement_interval: Duration::from_secs(24 * 60 * 60),
            feeler_interval: Duration::from_secs(2 * 60),
            address_book_file: None,
            // Bitcoin Core's.
            address_book_save_interval: Duration::from_secs(15 * 60),
            anchors_file: None,
            // Bitcoin Core's: a check every 10 minutes for a tip 3 block intervals old, and
            // every 45 seconds a look for the connection to close, which is 30 seconds old.
            stale_tip_check_interval: Duration::from_secs(10 * 60),
            stale_tip_block_intervals: 3,
            extra_outbound_check_interval: Duration::from_secs(45),
            extra_outbound_min_age: Duration::from_secs(30),
            seeds: Vec::new(),
            // Bitcoin Core's: 11 seconds, and 5 minutes with 1,000 addresses.
            seed_wait: Duration::from_secs(11),
            seed_wait_with_many_addresses: Duration::from_secs(5 * 60),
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
        /// What the operator of the peer compares with what the peer shows.
        session_value: SessionValue,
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
    /// The lowest height from which the node still holds the transactions of the current chain
    /// (`PruneFloors::bodies`), 1 on a node that pruned none: genesis has no transactions.
    /// Without an `inclusion` the transaction is in no block of the current chain from this
    /// height up, and may be in one below it.
    pub txs_kept_from_height: Height,
    /// `None` when no block of the current chain that the node holds the transactions of
    /// includes it. While the pruning pass is inside a block, its transactions that no batch
    /// got to yet are still included, below `txs_kept_from_height`.
    pub inclusion: Option<TxInclusion>,
    /// Where the transfer it requested stands ([`Node::delayed_status`]). It outlives the
    /// `inclusion`: pruning a block keeps the status of the transfers requested in it. `Ok(None)`
    /// for a transaction that requested no delayed transfer on the current chain.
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
    /// The RPC has a slot per transaction. A stored block must supply every body.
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
        let Some(tx_list) = storage.block_txs(hash) else {
            // The pruning pass deletes the lists of the blocks below a floor, but genesis: the
            // bodies' on the current chain, the undo records' off it. There the list is gone by
            // the node's own choice. A header held without its block, which was never validated,
            // had none.
            let floors = storage.prune_floors();
            let lists_floor = if chain.is_on_main_chain(hash) {
                floors.bodies
            } else {
                floors.undo
            };
            let pruned = stored.validated_secs.is_some()
                && Height::GENESIS < stored.height
                && stored.height < lists_floor;
            return Err(if pruned {
                BlockReadError::PrunedTxList(hash)
            } else {
                BlockReadError::MissingTxList(hash)
            });
        };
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
            let bodies = storage.block_bodies(
                &listed_tx_hashes(&tx_list),
                (parts.bodies && read_chain_state).then_some(hash),
            );
            if bodies.iter().any(Option::is_none) {
                error!(target: "net::service", %hash, "stored block is missing a transaction body");
            }
            bodies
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
    /// Every stored header has a transaction list, even on a side chain, but those the node
    /// pruned.
    MissingTxList(BlockHash),
    /// The node deleted the block's transaction list with the transactions' bodies: the block
    /// is past what the node keeps (its retention). Its header is still stored.
    PrunedTxList(BlockHash),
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
            Self::PrunedTxList(hash) => write!(
                formatter,
                "the node pruned the transaction list of block 0x{hash}"
            ),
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
    /// ([`Node::is_synced`]). A producer that has caught up once produces also when not,
    /// except while it syncs an interval from proofs.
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

/// The most addresses the service takes from its address book in one tick to find one to
/// dial. A local bound on the work of a tick: Bitcoin Core tries 100 in a pass.
const MAX_BOOK_SELECTIONS_PER_TICK: usize = 10;

/// A warning for an unreachable static peer is repeated every this many failed dials.
const STATIC_PEER_WARN_EVERY: u32 = 12;

enum Command {
    SubmitTransaction(Box<Transaction>, oneshot::Sender<SubmitOutcome>),
    SubmitTransactionTo(Box<Transaction>, PeerId, oneshot::Sender<SubmitOutcome>),
    PoolPeers(oneshot::Sender<Vec<(PeerId, SocketAddr)>>),
    RemoveStaticPeer(SocketAddr),
    RebroadcastTransaction(TxHash, oneshot::Sender<bool>),
    RequestCandidate(
        Address,
        oneshot::Sender<Result<AddressCandidate, CandidateRefusal>>,
    ),
    SubmitAuxProof(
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
    Connections(oneshot::Sender<Vec<ConnectionSummary>>),
    PeerCounts(oneshot::Sender<PeerCounts>),
    HasTx(TxHash, oneshot::Sender<bool>),
    Account(Address, oneshot::Sender<AccountRecord>),
    AccountAtHead(Address, bool, oneshot::Sender<AccountAtHead>),
    HeadWithHeader(oneshot::Sender<Option<HeadWithHeader>>),
    TxStatus(TxHash, oneshot::Sender<TxStatus>),
    TxStatuses(Vec<TxHash>, oneshot::Sender<Vec<TxStatus>>),
    BlockContents(
        BlockSelector,
        BlockParts,
        oneshot::Sender<Result<Option<BlockContents>, BlockReadError>>,
    ),
    SyncState(oneshot::Sender<SyncState>),
    RequestTemplate(oneshot::Sender<Option<Arc<SharedTemplate>>>),
    Header(BlockHash, oneshot::Sender<Option<StoredHeader>>),
    IsOwnBlock(BlockHash, oneshot::Sender<bool>),
    PoolSize(oneshot::Sender<usize>),
    MainChainAt(Height, oneshot::Sender<Option<BlockHash>>),
    BlockTransactions(BlockHash, oneshot::Sender<Option<Vec<Transaction>>>),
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
    discovery_stats: Arc<DiscoveryStats>,
    message_stats: Arc<MessageStats>,
    proof_check_stats: Arc<ProofCheckStats>,
    verification_stats: Arc<VerificationStats>,
}

impl NodeHandle {
    /// The rules a transaction's body is held to on its own, those of the node's network.
    pub const fn admission_rules(&self) -> AdmissionRules {
        self.admission_rules
    }

    /// The authorization proofs the service verified for its node since it started, and the
    /// time that took.
    pub fn proof_check_counts(&self) -> ProofCheckCounts {
        self.proof_check_stats.snapshot()
    }

    /// What the service's peer discovery holds, as of its last tick, and did since it started.
    pub fn discovery_counts(&self) -> DiscoveryCounts {
        self.discovery_stats.snapshot()
    }

    /// What the service's connections carried and what handling it cost since it started, at
    /// each kind's [`Message::kind`].
    pub fn message_stats(&self) -> [MessageKindStats; NUM_MESSAGE_KINDS] {
        self.message_stats.snapshot()
    }

    /// What verifying the signatures peers sent cost since the service started, in the order
    /// of [`SignatureScheme::ALL`].
    pub fn scheme_verifications(&self) -> [SchemeVerification; SignatureScheme::ALL.len()] {
        self.verification_stats.snapshot()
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
    /// like one fetched from a peer, and announced if it enters the pool, then once more at the
    /// next head change.
    pub async fn submit_transaction(
        &self,
        transaction: Transaction,
    ) -> Result<SubmitOutcome, ServiceStopped> {
        self.ask(|reply| Command::SubmitTransaction(Box::new(transaction), reply))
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
    /// node's side of `createauxblock` (design §6.8, [`Node::request_candidate`]). The service
    /// logs a warning when the candidate took the place of the oldest one at the cap.
    pub async fn request_candidate(
        &self,
        reward_address: Address,
    ) -> Result<Result<AddressCandidate, CandidateRefusal>, ServiceStopped> {
        self.ask(|reply| Command::RequestCandidate(reward_address, reply))
            .await
    }

    /// Reports a proof of work for the candidate `block_hash` that [`Self::request_candidate`]
    /// answered with, in the bytes pool software sends it: the node's side of
    /// `submitauxblock` (design §6.8, [`Node::submit_aux_proof`]). Returns the hash of
    /// the block the proof made, which is then the head.
    pub async fn submit_aux_proof(
        &self,
        block_hash: BlockHash,
        aux_pow_bytes: Vec<u8>,
    ) -> Result<Result<BlockHash, AuxProofRefusal>, ServiceStopped> {
        self.ask(|reply| Command::SubmitAuxProof(block_hash, aux_pow_bytes, reply))
            .await
    }

    /// The AuxPoW a stored block came with; `None` for genesis and for a block not stored.
    pub async fn aux_pow(&self, block_hash: BlockHash) -> Result<Option<AuxPow>, ServiceStopped> {
        self.ask(|reply| Command::AuxPow(block_hash, reply)).await
    }

    /// Offers an address to dial, e.g. a bootnode or a discovered peer. One whose IP is banned
    /// is ignored.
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

    /// The node's connections at one moment, in the order they were made: the feeler's, and
    /// those accepted whose preamble is awaited, included.
    pub async fn connections(&self) -> Result<Vec<ConnectionSummary>, ServiceStopped> {
        self.ask(Command::Connections).await
    }

    /// The connected peers by who opened the connection, both counts of one moment.
    pub async fn peer_counts(&self) -> Result<PeerCounts, ServiceStopped> {
        self.ask(Command::PeerCounts).await
    }

    /// Whether the node holds the body of `tx_hash` in the pool, in a stored block
    /// or for a pending block, regardless of signer keys or proof coverage.
    pub async fn has_tx(&self, tx_hash: TxHash) -> Result<bool, ServiceStopped> {
        self.ask(|reply| Command::HasTx(tx_hash, reply)).await
    }

    /// The account's record at the head.
    pub async fn account(&self, address: Address) -> Result<AccountRecord, ServiceStopped> {
        self.ask(|reply| Command::Account(address, reply)).await
    }

    /// The account's record and policy state at one head.
    pub async fn account_at_head(
        &self,
        address: Address,
        include_watcher_delay_level: bool,
    ) -> Result<AccountAtHead, ServiceStopped> {
        self.ask(|reply| Command::AccountAtHead(address, include_watcher_delay_level, reply))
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

    /// Requests the current template, rebuilding it if due: a mining call, which starts
    /// production on a node that has none. Returns `None` while the node has no template: it
    /// produces no blocks, or production waits for a sync.
    pub async fn request_template(&self) -> Result<Option<Arc<SharedTemplate>>, ServiceStopped> {
        self.ask(Command::RequestTemplate).await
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

    /// The signed copies listed by `block_hash`, in block order ([`Storage::block_copies`]).
    /// Returns `None` for an unknown block or one with a proven entry in place of signatures
    /// (design §8.7).
    pub async fn block_transactions(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<Vec<Transaction>>, ServiceStopped> {
        self.ask(|reply| Command::BlockTransactions(block_hash, reply))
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

    /// Where the node's proven chain ends (design §8.4).
    pub async fn proven_head(&self) -> Result<ProvenHead, ServiceStopped> {
        self.ask(Command::ProvenHead).await
    }

    /// The node's chain proof, if it holds one (design §8.4): its bytes included,
    /// about 1.2 MB under the standard format, so not for a caller that polls.
    pub async fn chain_proof(&self) -> Result<Option<ChainProof>, ServiceStopped> {
        self.ask(Command::ChainProof).await
    }

    /// What the node holds where its proven chain ends ([`Node::proven_end_proof`]): the
    /// chain proof a prover folds its next range onto, or why there is none.
    pub async fn proven_end_proof(&self) -> Result<ProvenEndProof, ServiceStopped> {
        self.ask(Command::ProvenEndProof).await
    }

    /// Takes the node's proven chain back to the end of the chain proof it holds
    /// ([`Node::rewind_proven_chain_to_held_proof`]), and returns where it then ends: for
    /// a prover that holds no chain proof at the proven chain's end.
    pub async fn rewind_proven_chain_to_held_proof(&self) -> Result<ProvenHead, ServiceStopped> {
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
    /// A message a peer sent.
    /// The service releases the permit after dispatching the message's actions.
    /// A control permit lets the gate forward the next control message.
    /// A bulk permit lets the reader read the next frame from this peer.
    Message(PeerId, Box<Message>, OwnedSemaphorePermit),
    Gone(PeerId),
    /// The connection is to be closed for a fault of the peer's.
    Faulted(PeerId, DisconnectReason),
}

/// What a peer's reader hands its gate.
enum Backlogged {
    /// A control message and the bytes of its frame. Boxed: a message that
    /// carries a header is far larger than the other variant.
    Message(Box<Message>, usize),
    /// The connection ended, for its reader or for its writer. The gate reports it once it
    /// has passed on the messages before.
    Closed,
    /// The reader got a frame that no correct peer sends. Reported as [`Backlogged::Closed`]
    /// is, after the messages before.
    Malformed,
}

/// What waits between a peer's reader and its gate: the count and the frame bytes of the control
/// messages, which the reader adds and the gate takes off.
#[derive(Debug, Default)]
struct Backlog {
    num_messages: AtomicUsize,
    num_bytes: AtomicUsize,
}

impl Backlog {
    /// Counts a message in, unless the backlog is over its limits with others in it.
    fn try_add(&self, frame_bytes: usize) -> bool {
        let num_messages = self.num_messages.load(Ordering::Relaxed);
        let num_bytes = self.num_bytes.load(Ordering::Relaxed);
        if num_messages > 0
            && (num_messages >= BACKLOG_MESSAGES || num_bytes + frame_bytes > BACKLOG_BYTES)
        {
            return false;
        }
        self.num_messages.fetch_add(1, Ordering::Relaxed);
        self.num_bytes.fetch_add(frame_bytes, Ordering::Relaxed);
        true
    }

    fn remove(&self, frame_bytes: usize) {
        self.num_messages.fetch_sub(1, Ordering::Relaxed);
        self.num_bytes.fetch_sub(frame_bytes, Ordering::Relaxed);
    }
}

/// A message in a peer's send queue.
struct Outgoing {
    /// The message's [`Message::kind`].
    kind: usize,
    /// The message's frame, before encryption.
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
/// count and the frame bytes, which the service adds and the peer's writer takes off.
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
    fn add(&self, frame_bytes: usize) {
        self.num_messages.fetch_add(1, Ordering::Relaxed);
        self.num_bytes.fetch_add(frame_bytes, Ordering::Relaxed);
    }

    fn remove(&self, frame_bytes: usize) {
        self.num_messages.fetch_sub(1, Ordering::Relaxed);
        self.num_bytes.fetch_sub(frame_bytes, Ordering::Relaxed);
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
    /// A peer whose connection is established. Boxed: it holds the state of the encryption, and
    /// is far larger than the other variants.
    Ready(Box<PeerLink>),
    DialFailed {
        addr: SocketAddr,
        failures: u32,
    },
    InboundFailed {
        addr: SocketAddr,
    },
}

/// The addresses in a node's book from which it gives its peers longer before it asks its
/// seeds (`seed_wait_with_many_addresses`), as in Bitcoin Core.
const MANY_BOOK_ADDRESSES: usize = 1_000;

/// The addresses `address_book` holds, in both tables.
fn num_book_addresses(address_book: &AddressBook) -> usize {
    // A local count of addresses, far below the largest `usize`.
    address_book
        .num_new()
        .saturating_add(address_book.num_tried())
}

/// How long a node that starts with `num_book_addresses` addresses in its book gives its
/// peers before it asks its seeds.
const fn seed_wait(config: &ServiceConfig, num_book_addresses: usize) -> Duration {
    if num_book_addresses >= MANY_BOOK_ADDRESSES {
        config.seed_wait_with_many_addresses
    } else {
        config.seed_wait
    }
}

/// Two random numbers of the system, or the error if it gave none for one of them.
fn two_random_numbers() -> Result<(u64, u64), getrandom::Error> {
    Ok((getrandom::u64()?, getrandom::u64()?))
}

/// What `choose` makes with random numbers of the system, or the error if the system gave
/// none for one of them: a zero stands for that number, and what was made with it is
/// dropped.
fn with_system_random<T>(
    choose: impl FnOnce(&mut dyn FnMut() -> u64) -> T,
) -> Result<T, getrandom::Error> {
    let mut random_error = None;
    let chosen = choose(&mut || {
        getrandom::u64().unwrap_or_else(|error| {
            random_error = Some(error);
            0
        })
    });
    match random_error {
        Some(error) => Err(error),
        None => Ok(chosen),
    }
}

/// The addresses the DNS has for `seed`, a `host:port` name, at that port, the first
/// [`MAX_ADDRESSES_PER_SEED`] of them, or the address an `ip:port` seed is. None if the name
/// does not resolve or the lookup takes longer than `timeout`: the caller is answered
/// either way, since it asks no further seed while it awaits one.
async fn look_up_seed(seed: &str, timeout: Duration) -> Vec<SocketAddr> {
    match tokio::time::timeout(timeout, tokio::net::lookup_host(seed)).await {
        Ok(Ok(addresses)) => addresses.take(MAX_ADDRESSES_PER_SEED).collect(),
        Ok(Err(error)) => {
            warn!(target: "net::service", %seed, %error, "seed not resolved");
            Vec::new()
        }
        Err(_) => {
            warn!(target: "net::service", %seed, "seed not resolved in time");
            Vec::new()
        }
    }
}

/// How long the lookup of a seed's name may take. The system's resolver has timeouts of its
/// own, which this bounds.
const SEED_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Answers of seeds that wait for the service: no more are awaited at once than seeds
/// asked at once.
const SEED_ANSWER_QUEUE: usize = 4;

/// What the DNS said of a seed.
struct SeedAnswer {
    seed: String,
    /// The addresses of the seed's name; none if the lookup failed.
    addresses: Vec<SocketAddr>,
}

/// An inbound connection whose preamble and key exchange are awaited.
struct AwaitedInbound {
    accepted_at: Instant,
    /// The task that reads the preamble and exchanges keys.
    task: JoinHandle<()>,
}

struct ConnectedPeer {
    addr: SocketAddr,
    direction: Direction,
    /// When the connection was made: for one the node accepted, when it accepted it, so that
    /// the preamble and the key exchange make no connection younger.
    connected_at: Instant,
    /// Whether the connection is the node's feeler, which it closes once the peer's handshake
    /// is taken (design §1.1).
    is_feeler: bool,
    /// Whether the address book was told that the connection to the peer worked, which it is
    /// when the node takes the handshake of a peer it dialed.
    is_marked_good: bool,
    send_queue: mpsc::Sender<Outgoing>,
    send_load: Arc<SendLoad>,
    tasks: Vec<JoinHandle<()>>,
    /// The number of the `Ping` the peer has yet to answer, which was sent at `last_ping`.
    ping_in_flight: Option<PingNonce>,
    /// When the last `Ping` was sent to the peer, or when the peer was registered if none
    /// was: for a connection the node accepted, after its key exchange.
    last_ping: Instant,
    /// The shortest time the peer took to answer a `Ping`, or `None` if it answered none.
    min_ping: Option<Duration>,
    /// When the peer last sent a transaction that the node took into its pool, if it did.
    last_novel_tx: Option<Instant>,
    /// When the peer last sent a block that the node connected, if it did.
    last_novel_block: Option<Instant>,
    address_exchange: AddressExchange,
    /// The node's address as the peer sees it, from the peer's handshake once the node has
    /// taken it.
    observed_own_address: Option<PeerAddress>,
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

    /// Records that the peer answered a `Ping` after `ping`.
    fn record_ping(&mut self, ping: Duration) {
        self.min_ping = Some(self.min_ping.map_or(ping, |min_ping| min_ping.min(ping)));
    }

    /// Records what a message of the peer, handled at `handled_at`, brought that the node
    /// did not have: a transaction it took into its pool, a block it connected. The node
    /// counted `before` when the message came and `after` once it was handled. These
    /// protect the peer's connection when the inbound slots are full (design §1.4).
    fn record_novelty(&mut self, before: NodeMetrics, after: NodeMetrics, handled_at: Instant) {
        if after.txs_pooled > before.txs_pooled {
            self.last_novel_tx = Some(handled_at);
        }
        if after.blocks_connected > before.blocks_connected {
            self.last_novel_block = Some(handled_at);
        }
    }

    fn close(self) {
        for task in self.tasks {
            task.abort();
        }
    }
}

/// Starts the service around `node`; returns its handle and the task running it.
pub async fn start<S, R>(
    node: Node<S, R>,
    config: ServiceConfig,
) -> io::Result<(NodeHandle, JoinHandle<()>)>
where
    S: Storage + Send + 'static,
    R: ConsensusRules + Send + 'static,
{
    let (service, handle) = build(node, config).await?;
    Ok((handle, tokio::spawn(service.run())))
}

/// The service and its handle, with no task running it yet.
async fn build<S, R>(
    node: Node<S, R>,
    config: ServiceConfig,
) -> io::Result<(Service<S, R>, NodeHandle)>
where
    S: Storage + Send + 'static,
    R: ConsensusRules + Send + 'static,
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
    let discovery_stats = Arc::new(DiscoveryStats::default());
    let message_stats = Arc::new(MessageStats::default());
    let proof_check_stats = Arc::new(ProofCheckStats::default());
    let verification_stats = Arc::new(VerificationStats::default());
    let manager = PeerManager::new(config.peer_manager);
    let admission_rules = node.admission_rules();
    // Read on the caller's task, before the service runs: at most
    // `AddressBook::MAX_ENCODED_BYTES`, about 9 MB, once.
    let stored_book = match &config.address_book_file {
        Some(path) => address_book_file::load(path, config.address_policy)?,
        None => None,
    };
    let address_book = match stored_book {
        Some(stored_book) => {
            info!(target: "net::service", num_new = stored_book.num_new(), num_tried = stored_book.num_tried(), "loaded the address book");
            stored_book
        }
        None => {
            // The key must be one no peer can guess, so without the system's random numbers
            // there is no address book and no service.
            // The key's bytes are wiped here too: the key takes a copy of them.
            let mut book_key_bytes = Zeroizing::new([0; BookKey::BYTES]);
            getrandom::fill(book_key_bytes.as_mut_slice()).map_err(io::Error::other)?;
            AddressBook::new(BookKey::new(*book_key_bytes), config.address_policy)
        }
    };
    let anchors = match &config.anchors_file {
        Some(path) => anchors_file::take(path)?,
        None => Vec::new(),
    };
    if !anchors.is_empty() {
        info!(target: "net::service", num_anchors = anchors.len(), "loaded the anchors");
    }
    let started = Instant::now();
    let next_book_save_at = timer_after(started, config.address_book_save_interval);
    let first_feeler_delay = forward_delay(
        config.feeler_interval,
        getrandom::u64().map_err(io::Error::other)?,
    );
    let next_feeler_at = timer_after(started, first_feeler_delay);
    let stale_tip_watch = StaleTipWatch::new(
        node.head().hash,
        started,
        timer_after(started, config.stale_tip_check_interval),
    );
    let next_extra_outbound_check_at = timer_after(started, config.extra_outbound_check_interval);
    let seed_wait = seed_wait(&config, num_book_addresses(&address_book));
    let seed_schedule = SeedSchedule::new(
        config.seeds.clone(),
        getrandom::u64().map_err(io::Error::other)?,
        seed_wait,
        started,
    );
    let (seed_answers_tx, seed_answers_rx) = mpsc::channel(SEED_ANSWER_QUEUE);
    let service = Service {
        node,
        config,
        manager,
        next_peer_id: 1,
        peers: HashMap::new(),
        inbound_tx,
        inbound_rx,
        commands_rx,
        events: events_tx.clone(),
        links_tx,
        links_rx,
        listener,
        discovery_stats: Arc::clone(&discovery_stats),
        message_stats: Arc::clone(&message_stats),
        delayed_tx_requests: BinaryHeap::new(),
        proof_check_stats: Arc::clone(&proof_check_stats),
        verification_stats: Arc::clone(&verification_stats),
        proof_checks: JoinSet::new(),
        listing_replies: HashMap::new(),
        address_book,
        address_answer_cache: AddressAnswerCache::default(),
        listen_address: local_addr.map(PeerAddress::new),
        next_feeler_at,
        next_book_save_at,
        book_save: None,
        anchors,
        awaited_inbound: HashMap::new(),
        stale_tip_watch,
        next_extra_outbound_check_at,
        seed_schedule,
        seed_answers_tx,
        seed_answers_rx,
    };
    let handle = NodeHandle {
        admission_rules,
        commands: commands_tx,
        events: events_tx,
        local_addr,
        discovery_stats,
        message_stats,
        proof_check_stats,
        verification_stats,
    };
    Ok((service, handle))
}

struct Service<S, R> {
    node: Node<S, R>,
    config: ServiceConfig,
    manager: PeerManager,
    next_peer_id: u64,
    peers: HashMap<PeerId, ConnectedPeer>,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    commands_rx: mpsc::Receiver<Command>,
    events: broadcast::Sender<NodeEvent>,
    links_tx: mpsc::Sender<LinkEvent>,
    links_rx: mpsc::Receiver<LinkEvent>,
    listener: Option<TcpListener>,
    discovery_stats: Arc<DiscoveryStats>,
    message_stats: Arc<MessageStats>,
    /// The node's batches of delayed transaction requests, each with the time its delay ends,
    /// the earliest first.
    delayed_tx_requests: BinaryHeap<Reverse<(tokio::time::Instant, u64)>>,
    proof_check_stats: Arc<ProofCheckStats>,
    verification_stats: Arc<VerificationStats>,
    /// The proofs being verified for the node ([`Action::VerifyProof`]), each on a blocking
    /// thread: verifying one takes about half a second under the standard format (design §8.1),
    /// which the service task does not spend. The node asks for few at a time, so this starts few
    /// threads.
    proof_checks: JoinSet<ProofChecked>,
    /// Who waits for the result of each listing a caller gave ([`Command::ExtendProvenChain`]),
    /// by the check of its proof.
    listing_replies: HashMap<ProofCheckId, oneshot::Sender<Result<(), ExtendProvenChainError>>>,
    /// The addresses of nodes the service heard of from its peers (design §1.5): the book of
    /// its file, if it has one and the file is there, and else an empty one with a new key.
    address_book: AddressBook,
    /// The answer the service gives the peers that ask it for addresses, while it keeps one
    /// (design §1.5).
    address_answer_cache: AddressAnswerCache,
    /// The address the service listens at, or `None` if it takes no connections.
    listen_address: Option<PeerAddress>,
    /// When the next feeler connection is due.
    next_feeler_at: Instant,
    /// When the address book is next written to its file.
    next_book_save_at: Instant,
    /// The task that writes the address book to its file, if one was started: one at a time.
    book_save: Option<JoinHandle<()>>,
    /// The anchors the node has yet to dial: the peers it was connected to for blocks alone
    /// when it last stopped (design §1.5).
    anchors: Vec<PeerAddress>,
    /// The inbound connections whose preamble and key exchange are awaited, which hold an
    /// inbound slot and may be closed for a new connection like those of peers.
    awaited_inbound: HashMap<SocketAddr, AwaitedInbound>,
    /// The tip of the node's chain, and when it is next checked for being stale.
    stale_tip_watch: StaleTipWatch,
    /// When the service next looks for an outbound connection to close as one too many.
    next_extra_outbound_check_at: Instant,
    /// The seeds the node has yet to ask, and when.
    seed_schedule: SeedSchedule,
    seed_answers_tx: mpsc::Sender<SeedAnswer>,
    seed_answers_rx: mpsc::Receiver<SeedAnswer>,
}

impl<S, R> Service<S, R>
where
    S: Storage + Send + 'static,
    R: ConsensusRules + Send + 'static,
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
                        self.handle_message(peer, *message);
                        Some(being_handled)
                    }
                    Inbound::Gone(peer) => {
                        self.drop_peer(peer);
                        None
                    }
                    Inbound::Faulted(peer, reason) => {
                        self.drop_faulted_peer(peer, reason);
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
                Some(answer) = self.seed_answers_rx.recv() => {
                    self.handle_seed_answer(answer);
                    None
                }
                Some(joined) = self.proof_checks.join_next() => {
                    self.on_proof_checked(joined);
                    None
                }
                _ = ticker.tick() => {
                    let now = now_secs();
                    self.node.tick(now);
                    self.watch_for_stale_tip(Instant::now());
                    self.ask_seeds();
                    self.refill_dials();
                    self.ping_peers();
                    self.announce_own_address();
                    self.send_forwarded_addresses();
                    self.save_address_book_when_due();
                    self.report_discovery_sizes();
                    None
                }
            };
            self.dispatch_actions();
            drop(being_handled);
        }
        self.save_anchors();
        for (_, peer) in self.peers.drain() {
            peer.close();
        }
        self.save_address_book_at_stop().await;
        info!(target: "net::service", "stopped");
    }

    /// The node's connections, in the order they were made. Those whose preamble is awaited
    /// are among them, since they hold inbound slots.
    fn connections(&self) -> Vec<ConnectionSummary> {
        let mut connections: Vec<(Instant, ConnectionSummary)> = self
            .peers
            .iter()
            .map(|(peer, connected)| {
                let kind = match connected.direction {
                    Direction::Inbound => ConnectionKind::Inbound,
                    Direction::Outbound => {
                        ConnectionKind::Outbound(self.manager.dial_kind(connected.addr))
                    }
                };
                let summary = ConnectionSummary {
                    addr: connected.addr,
                    kind,
                    is_handshaken: self.is_handshaken(*peer),
                };
                (connected.connected_at, summary)
            })
            .chain(self.awaited_inbound.iter().map(|(addr, awaited)| {
                let summary = ConnectionSummary {
                    addr: *addr,
                    kind: ConnectionKind::Inbound,
                    is_handshaken: false,
                };
                (awaited.accepted_at, summary)
            }))
            .collect();
        connections.sort_unstable_by_key(|(made_at, summary)| (*made_at, summary.addr));
        connections
            .into_iter()
            .map(|(_, summary)| summary)
            .collect()
    }

    /// Tells whoever reports the service's figures what its address book and its connections
    /// hold now.
    fn report_discovery_sizes(&self) {
        self.discovery_stats.set_sizes(DiscoverySizes {
            num_new_addresses: self.address_book.num_new(),
            num_tried_addresses: self.address_book.num_tried(),
            num_waiting_addresses: self.address_book.num_waiting(),
            num_inbound: self.manager.num_inbound(),
            num_full_relay_outbound: self.manager.num_full_relay_outbound(),
            num_blocks_only_outbound: self.manager.num_blocks_only_outbound(),
        });
    }

    /// Writes the address book to its file when a write is due and none is under way
    /// (design §1.5), on a thread that may block: the file is synced to disk.
    fn save_address_book_when_due(&mut self) {
        let Some(path) = &self.config.address_book_file else {
            return;
        };
        let now = Instant::now();
        if now < self.next_book_save_at
            || self
                .book_save
                .as_ref()
                .is_some_and(|save| !save.is_finished())
        {
            return;
        }
        self.next_book_save_at = timer_after(now, self.config.address_book_save_interval);
        let path = path.clone();
        let encoded_book = self.address_book.encode();
        self.book_save = Some(tokio::task::spawn_blocking(move || {
            if let Err(error) = address_book_file::store(&path, &encoded_book) {
                error!(target: "net::service", path = %path.display(), %error, "the address book was not stored");
            }
        }));
    }

    /// Writes the node's anchors to their file as the service stops (design §1.5): the peers
    /// it dialed for blocks alone and whose handshake it took, but for one its caller has
    /// since named as a peer, which the node dials to carry everything. With none, it writes
    /// no file: the one of the last start was removed when it was read.
    fn save_anchors(&self) {
        let Some(path) = &self.config.anchors_file else {
            return;
        };
        let anchors: Vec<PeerAddress> = self
            .peers
            .values()
            .filter(|peer| {
                peer.is_marked_good
                    && self.manager.is_blocks_only(peer.addr)
                    && !self.manager.is_static_peer(peer.addr)
            })
            .map(|peer| PeerAddress::new(peer.addr))
            .take(MAX_ANCHORS)
            .collect();
        if anchors.is_empty() {
            return;
        }
        // The service does nothing else any more, so the write may block it.
        if let Err(error) = anchors_file::store(path, &anchors) {
            error!(target: "net::service", path = %path.display(), %error, "the anchors were not stored");
        }
    }

    /// Writes the address book to its file as the service stops, after a write under way: a
    /// node that starts again knows the addresses it knew.
    async fn save_address_book_at_stop(&mut self) {
        let Some(path) = &self.config.address_book_file else {
            return;
        };
        if let Some(save) = self.book_save.take()
            && let Err(error) = save.await
        {
            // A write that failed logged it. Either way the write below takes its place.
            error!(target: "net::service", %error, "the task that stored the address book did not finish");
        }
        // The service does nothing else any more, so the write may block it.
        if let Err(error) = address_book_file::store(path, &self.address_book.encode()) {
            error!(target: "net::service", path = %path.display(), %error, "the address book was not stored");
        }
    }

    /// Hands the node a message `peer` sent, unless it is one the service takes itself (a
    /// `Ping`, a `Pong`, a `GetAddr` or an `Addr`), and counts what handling it cost.
    fn handle_message(&mut self, peer: PeerId, message: Message) {
        let kind = message.kind();
        let sole_scheme = sole_scheme(&message);
        let before = HandlingSnapshot::of(&self.node);
        let started = Instant::now();
        let observed_own_address = match &message {
            Message::Handshake(handshake) => Some(handshake.observed_address),
            _ => None,
        };
        if !self.handle_keepalive(peer, &message) && !self.handle_address_message(peer, &message) {
            let metrics_before = self.node.metrics();
            self.node.handle_message(peer, message, now_secs());
            let metrics_after = self.node.metrics();
            if let Some(connected) = self.peers.get_mut(&peer) {
                connected.record_novelty(metrics_before, metrics_after, started);
            }
        }
        // The address of a handshake the node took: a second handshake disconnects the peer.
        if let Some(address) = observed_own_address
            && self.is_handshaken(peer)
            && let Some(connected) = self.peers.get_mut(&peer)
        {
            connected.observed_own_address = Some(address);
            // A peer the node dialed answered at the address the node dialed. One that dialed
            // the node shows nothing of the address it listens at.
            if connected.direction == Direction::Outbound {
                connected.is_marked_good = true;
                self.discovery_stats
                    .record_dial_answered(self.manager.dial_kind(connected.addr));
                let outcome = self
                    .address_book
                    .mark_good(PeerAddress::new(connected.addr), now_secs());
                debug!(target: "net::service", %peer, ?outcome, "a dialed peer answered");
            }
        }
        // The feeler's address answered, which is all a feeler connection is for.
        if self
            .peers
            .get(&peer)
            .is_some_and(|connected| connected.is_feeler && connected.is_marked_good)
        {
            debug!(target: "net::service", %peer, "the feeler's address answered: closing the connection");
            self.drop_peer(peer);
        }
        let elapsed = started.elapsed();
        self.message_stats.record_handling(kind, elapsed);
        if let Some(scheme) = sole_scheme
            && let Some(num_signatures_verified) =
                num_signatures_verified(before, HandlingSnapshot::of(&self.node))
        {
            self.verification_stats
                .record(scheme, num_signatures_verified, elapsed);
        }
        // What the node sends in answer goes first: a peer's handshake may start a sync, which
        // does not wait behind the question for addresses.
        self.dispatch_actions();
        self.ask_for_addresses(peer);
    }

    /// The account at `address` as the node holds it now.
    fn account_at_head(
        &self,
        address: Address,
        include_watcher_delay_level: bool,
    ) -> AccountAtHead {
        AccountAtHead {
            head: self.node.head(),
            record: self.node.account(address),
            policy_state: self
                .node
                .account_policy_state(address, include_watcher_delay_level),
        }
    }

    fn tx_status(&self, tx_hash: TxHash) -> TxStatus {
        TxStatus {
            head: self.node.head(),
            txs_kept_from_height: self.node.storage().prune_floors().bodies,
            inclusion: self.node.tx_inclusion(tx_hash),
            delayed: self.node.delayed_status(tx_hash),
        }
    }

    /// Returns `false` on shutdown.
    fn handle_command(&mut self, command: Command) -> bool {
        let now = now_secs();
        match command {
            Command::SubmitTransaction(transaction, reply) => {
                let _ = reply.send(self.node.submit_transaction(*transaction, now));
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
            Command::RequestCandidate(reward_address, reply) => {
                let candidate = self.node.request_candidate(reward_address, now);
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
            Command::SubmitAuxProof(block_hash, aux_pow_bytes, reply) => {
                let _ = reply.send(self.node.submit_aux_proof(block_hash, &aux_pow_bytes, now));
            }
            Command::AuxPow(block_hash, reply) => {
                let _ = reply.send(self.node.storage().aux_pow(block_hash));
            }
            Command::AddCandidate(addr) => {
                if !self.node.is_banned(addr.ip(), now) {
                    self.manager.add_candidate(addr);
                }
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
            Command::Connections(reply) => {
                let _ = reply.send(self.connections());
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
            Command::AccountAtHead(address, include_watcher_delay_level, reply) => {
                let _ = reply.send(self.account_at_head(address, include_watcher_delay_level));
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
            Command::RequestTemplate(reply) => {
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
                let _ = reply.send(self.node.block_transactions(block_hash));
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
                self.node.rewind_proven_chain_to_held_proof();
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
        // Sending a queued message can drop a stalled peer and ban its IP. That comes first, so
        // that no address the ban covers is dialed.
        self.dispatch_actions();
        let now = now_secs();
        let dials = self
            .manager
            .next_dials(|ip| self.node.is_banned(ip, now), now);
        for (addr, failures) in dials {
            self.discovery_stats.record_dial_started(DialKind::Given);
            self.spawn_dial(addr, failures);
        }
        // The book first settles the addresses that wait for a slot of its tried table.
        self.record_connected_occupants(now);
        self.address_book.resolve_collisions(now);
        self.dial_from_book(now);
        self.dial_feeler(now);
    }

    /// Dials one address the address book chooses, if an outbound slot is free that no peer
    /// the node was given holds or waits for (design §1.1): at most one each time the dials
    /// are refilled, into a slot that carries everything if one is free, and else into one
    /// for blocks alone. While the tip of the node's chain is stale, one more slot that
    /// carries everything is free ([`Self::watch_for_stale_tip`]). While the node has
    /// anchors left (design §1.5), it dials one of them into a free slot for blocks alone
    /// instead. As in Bitcoin Core, no address is dialed
    /// in the network group of a peer the node dialed or is dialing, so that one network
    /// cannot hold every outbound slot, none of the book that a connection was tried to in
    /// the last 10 minutes, and none of a peer the node is connected to or dialing.
    fn dial_from_book(&mut self, now: u64) {
        // An anchor waits for a free slot for blocks alone, so with no slot free there is
        // nothing to do, and no group to look up.
        if self.manager.free_book_slot().is_none() {
            return;
        }
        let policy = self.config.address_policy;
        let outbound_groups: Vec<NetGroup> = self
            .manager
            .outbound_and_dialing()
            .map(|addr| policy.group(PeerAddress::new(addr)))
            .collect();
        // The anchors come before any address of the book, as in Bitcoin Core: a book that
        // was filled with an attacker's addresses does not decide every first connection.
        while self
            .manager
            .has_free_outbound_slot(OutboundSlot::BlocksOnly)
            && let Some(anchor) = self.anchors.pop()
        {
            if policy.accepts(anchor)
                && self.dial_into_slot(anchor, OutboundSlot::BlocksOnly, &outbound_groups, now)
            {
                return;
            }
            debug!(target: "net::service", addr = %anchor.socket_addr(), "an anchor is not dialed: the policy refuses it, or it is banned, connected to or in the network group of an outbound peer");
        }
        let Some(slot) = self.manager.free_book_slot() else {
            return;
        };
        let dialed =
            self.dial_one_of_book(SelectFrom::EitherTable, None, now, |service, address| {
                service.dial_into_slot(address, slot, &outbound_groups, now)
            });
        if let Err(error) = dialed {
            error!(target: "net::service", %error, "no random numbers to choose an address to dial with: none dialed");
        }
    }

    /// Has `try_dial` dial one address of the book at `now`, in seconds since the Unix epoch.
    /// The addresses taken are `first`, if there is one, and then those the book chooses from
    /// `tables`, until `try_dial` dials one and returns true, the book chooses none, or
    /// [`MAX_BOOK_SELECTIONS_PER_TICK`] were taken. One a connection was tried to less than
    /// 10 minutes before `now` ([`AddressBook::was_tried_recently`]) counts among those taken
    /// and is not offered to `try_dial`. An anchor is not dialed through this: it is dialed
    /// whenever it was last tried, so that a node that starts again soon after it connected
    /// to one still dials it. The error is the system's, if it gave no random numbers to
    /// choose an address with: none is dialed after it.
    fn dial_one_of_book(
        &mut self,
        tables: SelectFrom,
        mut first: Option<PeerAddress>,
        now: u64,
        mut try_dial: impl FnMut(&mut Self, PeerAddress) -> bool,
    ) -> Result<(), getrandom::Error> {
        for _ in 0..MAX_BOOK_SELECTIONS_PER_TICK {
            let selected = match first.take() {
                Some(address) => Some(address),
                None => self.select_from_book(tables, now)?,
            };
            let Some(address) = selected else {
                break;
            };
            if !self.address_book.was_tried_recently(address, now) && try_dial(self, address) {
                break;
            }
        }
        Ok(())
    }

    /// Allows one outbound connection that carries everything beyond `max_outbound` while the
    /// tip of the node's chain is stale (design §1.1), which [`Self::dial_from_book`] then
    /// makes, and has the one too many closed ([`Self::close_extra_outbound`]). As in Bitcoin
    /// Core, the tip is checked every `stale_tip_check_interval` and is stale when it has
    /// been the same for more than `stale_tip_block_intervals` block intervals with no sync
    /// under way that a header backs: peers that all withhold blocks show nothing else. Only
    /// a header the node checked whose block it has not stored counts
    /// ([`Node::has_header_backed_sync`]), not a sync that has only asked, which any peer
    /// starts with the work its `Handshake` claims. A tip that is found not stale takes the
    /// extra slot back. `now` is the time of the call.
    fn watch_for_stale_tip(&mut self, now: Instant) {
        self.stale_tip_watch.observe(self.node.head().hash, now);
        if now >= self.next_extra_outbound_check_at {
            self.next_extra_outbound_check_at =
                timer_after(now, self.config.extra_outbound_check_interval);
            self.close_extra_outbound();
        }
        // A local timer: a product that cannot be represented is the longest time.
        let stale_after = Duration::from_secs(
            self.node
                .config()
                .block_interval_secs
                .saturating_mul(u64::from(self.config.stale_tip_block_intervals)),
        );
        let Some(is_stale) = self.stale_tip_watch.check_when_due(
            now,
            stale_after,
            self.config.stale_tip_check_interval,
            self.node.has_header_backed_sync(),
        ) else {
            return;
        };
        if is_stale && !self.manager.allows_extra_full_relay() {
            info!(target: "net::service", ?stale_after, "the chain's tip is stale: one more outbound connection is allowed");
        }
        self.manager.allow_extra_full_relay(is_stale);
    }

    /// Closes one outbound connection if more of the slots that carry everything are held
    /// than `max_outbound` (design §1.1), by peers whose handshake the node took and by
    /// the manager's candidates: of the connections to addresses its
    /// book chose, the one that least recently sent a block the node connected, and of
    /// equals the one made last, so the extra connection itself unless it brought a block
    /// or is to a peer the node was given, which took the extra slot before the book could.
    /// The candidates are the peers the node was given that wait to be dialed, whatever
    /// each waits for: its first dial, the retry time after a dial that failed or a
    /// connection that closed, or the end of a ban. One counts because the book leaves it
    /// a slot only while one is free: without that, a connection the book made into the
    /// extra slot would keep it from being dialed once the slot is taken back, and so would
    /// the book's connections that hold every slot when a peer is given.
    /// As in Bitcoin Core, a connection younger than `extra_outbound_min_age`, or one a sync
    /// is under way on (of headers, of blocks, or of an interval from proofs), is kept, and
    /// looked at again next time. Once a connection is closed
    /// the extra slot is taken back until the tip is next found stale, which bounds the
    /// connections a node makes for it. No connection to a peer the node was given is closed.
    fn close_extra_outbound(&mut self) {
        let num_slots_held = self
            .full_relay_outbound_peers()
            .count()
            .checked_add(self.manager.num_candidates())
            .expect("the peers and the candidates are held in memory, so their counts sum below the largest usize");
        if num_slots_held <= self.config.peer_manager.max_outbound {
            return;
        }
        let candidates: Vec<ExtraOutboundCandidate> = self
            .book_outbound_peers()
            .map(|(peer, connected)| ExtraOutboundCandidate {
                peer,
                last_novel_block: connected.last_novel_block,
            })
            .collect();
        let Some(peer) = least_useful_outbound(&candidates) else {
            return;
        };
        let is_young = self.peers.get(&peer).is_some_and(|connected| {
            connected.connected_at.elapsed() < self.config.extra_outbound_min_age
        });
        if is_young || self.node.is_syncing_with(peer) {
            debug!(target: "net::service", %peer, "keeping the outbound connection that is one too many: it is new, or a sync is under way on it");
            return;
        }
        info!(target: "net::service", %peer, "closing the outbound connection that least recently brought a block: one too many");
        self.drop_peer(peer);
        self.manager.allow_extra_full_relay(false);
    }

    /// The peers the node dialed to carry everything and whose handshake it took: no feeler
    /// and none for blocks alone.
    fn full_relay_outbound_peers(&self) -> impl Iterator<Item = (PeerId, &ConnectedPeer)> {
        self.peers
            .iter()
            .filter(|(_, connected)| {
                connected.direction == Direction::Outbound
                    && connected.is_marked_good
                    && !connected.is_feeler
                    && !self.manager.is_blocks_only(connected.addr)
            })
            .map(|(peer, connected)| (*peer, connected))
    }

    /// Those of [`Self::full_relay_outbound_peers`] at addresses the address book chose,
    /// without any the caller named since.
    fn book_outbound_peers(&self) -> impl Iterator<Item = (PeerId, &ConnectedPeer)> {
        self.full_relay_outbound_peers().filter(|(_, connected)| {
            self.manager.is_from_book(connected.addr)
                && !self.manager.is_static_peer(connected.addr)
        })
    }

    /// Asks the seeds that are due for addresses (design §1.1), each on a task of its own,
    /// which looks the seed's name up and reports what it has. As in Bitcoin Core, a node
    /// whose book is empty asks at once, and one whose book holds an address asks only if
    /// that has brought it fewer than 2 outbound peers of the book when the wait is over.
    fn ask_seeds(&mut self) {
        let is_book_empty = num_book_addresses(&self.address_book) == 0;
        let seeds = self.seed_schedule.next_seeds(
            Instant::now(),
            is_book_empty,
            self.book_outbound_peers().count(),
        );
        for seed in seeds {
            info!(target: "net::service", %seed, "asking a seed for addresses");
            let seed_answers_tx = self.seed_answers_tx.clone();
            tokio::spawn(async move {
                let addresses = look_up_seed(&seed, SEED_LOOKUP_TIMEOUT).await;
                // The service has stopped if it does not take the answer.
                let _ = seed_answers_tx.send(SeedAnswer { seed, addresses }).await;
            });
        }
    }

    /// Puts the addresses a seed has, the first [`MAX_ADDRESSES_PER_SEED`] of them, in the
    /// address book (design §1.1), each as last seen
    /// some days ago, since the seed says nothing of when, and all as reported by the first
    /// of them: the book then holds what one seed says to the buckets of one source, as it
    /// holds a peer's reports. The policy's addresses alone are taken.
    fn handle_seed_answer(&mut self, answer: SeedAnswer) {
        self.seed_schedule.answered();
        let SeedAnswer { seed, addresses } = answer;
        let Some(source) = addresses.first().copied().map(PeerAddress::new) else {
            return;
        };
        let now = now_secs();
        let mut num_added: usize = 0;
        for addr in addresses.iter().take(MAX_ADDRESSES_PER_SEED) {
            let (age_random, book_random) = match two_random_numbers() {
                Ok(random_numbers) => random_numbers,
                Err(error) => {
                    error!(target: "net::service", %seed, %error, "no random numbers for a seed's address: not taken");
                    continue;
                }
            };
            let report = AddressReport {
                address: PeerAddress::new(*addr),
                last_seen: seeded_last_seen(now, age_random),
                source,
                time_penalty_secs: 0,
            };
            if self.address_book.add(report, now, book_random) {
                // A count of at most `MAX_ADDRESSES_PER_SEED`.
                num_added = num_added.saturating_add(1);
            }
        }
        info!(target: "net::service", %seed, num_addresses = addresses.len(), num_added, "a seed answered");
    }

    /// Dials `address` into a free outbound slot of kind `slot` and returns whether it did.
    /// It does not if the address is in one of `outbound_groups`, the network groups of the
    /// peers the node dialed or is dialing, is of a peer the node is connected to or dialing,
    /// or is banned.
    fn dial_into_slot(
        &mut self,
        address: PeerAddress,
        slot: OutboundSlot,
        outbound_groups: &[NetGroup],
        now: u64,
    ) -> bool {
        let addr = address.socket_addr();
        if outbound_groups.contains(&self.config.address_policy.group(address))
            || self.is_connected_to_or_banned(address, now)
            || !self.manager.start_book_dial(addr, slot)
        {
            return false;
        }
        debug!(target: "net::service", %addr, ?slot, "dialing an address of the book or an anchor");
        self.discovery_stats
            .record_dial_started(self.manager.dial_kind(addr));
        self.spawn_dial(addr, 0);
        true
    }

    /// Opens a feeler connection when one is due (design §1.1): a connection to an address of
    /// the book that only tests it, and which the node closes once the peer's handshake is
    /// taken. As in Bitcoin Core, a node makes one only while it has no free outbound slot of
    /// either kind, since a free slot is filled from the book, and has one at a time. The address is the
    /// occupant of a tried slot that another address waits for, if any waits, and otherwise
    /// one of the new table. The network group of an outbound peer does not rule an address
    /// out, as it holds no slot.
    fn dial_feeler(&mut self, now: u64) {
        let instant_now = Instant::now();
        if instant_now < self.next_feeler_at
            || self.manager.free_book_slot().is_some()
            || self.manager.has_feeler()
        {
            return;
        }
        let (delay_random, collision_random) = match two_random_numbers() {
            Ok(random_numbers) => random_numbers,
            Err(error) => {
                error!(target: "net::service", %error, "no random numbers for a feeler connection: tried again next tick");
                return;
            }
        };
        self.next_feeler_at = timer_after(
            instant_now,
            forward_delay(self.config.feeler_interval, delay_random),
        );
        // An occupant the node is dialing is passed over below, as every address of a peer
        // the node is connected to or dialing is.
        let tested_occupant = self.address_book.select_tried_collision(collision_random);
        let tested = self.dial_one_of_book(
            SelectFrom::NewTable,
            tested_occupant,
            now,
            |service, address| {
                let addr = address.socket_addr();
                if service.is_connected_to_or_banned(address, now)
                    || !service.manager.start_feeler(addr)
                {
                    return false;
                }
                debug!(target: "net::service", %addr, "testing an address of the book");
                service
                    .discovery_stats
                    .record_dial_started(DialKind::Feeler);
                service.spawn_dial(addr, 0);
                true
            },
        );
        if let Err(error) = tested {
            error!(target: "net::service", %error, "no random numbers to choose an address to test with: none tested");
        }
    }

    /// The address the book chooses from `tables` at `now`, or `None` if it chooses none. A
    /// selection is used only if every number of it came from the system: a zero stands for
    /// one that did not, and the address chosen with it is not returned.
    fn select_from_book(
        &self,
        tables: SelectFrom,
        now: u64,
    ) -> Result<Option<PeerAddress>, getrandom::Error> {
        with_system_random(|mut random| self.address_book.select(tables, now, &mut random))
    }

    /// Records in the book a connection that worked for each occupant of a tried slot that an
    /// address waits for and that the node has a connection with (design §1.1): such a peer
    /// answers, and no feeler tests it, so without this the address that waits would take
    /// its slot untested. A dial under way shows nothing yet.
    fn record_connected_occupants(&mut self, now: u64) {
        let policy = self.config.address_policy;
        let connected_occupants: Vec<PeerAddress> = self
            .address_book
            .awaited_occupants()
            .filter(|occupant| {
                self.manager.connected().any(|connected_addr| {
                    policy.is_same_peer(*occupant, PeerAddress::new(connected_addr))
                })
            })
            .collect();
        for occupant in connected_occupants {
            let outcome = self.address_book.mark_good(occupant, now);
            debug!(target: "net::service", addr = %occupant.socket_addr(), ?outcome, "the occupant of a tried slot is connected");
        }
    }

    /// Whether a connection the node has or is dialing stands for one to `address` under the
    /// network's address policy, whichever side opened it. A connection the node accepted
    /// counts before its preamble is read.
    fn is_connected_to_peer_of(&self, address: PeerAddress) -> bool {
        let policy = self.config.address_policy;
        self.manager
            .connected_and_dialing()
            .any(|connected_addr| policy.is_same_peer(address, PeerAddress::new(connected_addr)))
    }

    /// Whether no connection is dialed to `address` at `now` whatever it would be for: the
    /// node is connected to its peer or dialing it, or its IP is banned.
    fn is_connected_to_or_banned(&self, address: PeerAddress, now: u64) -> bool {
        self.is_connected_to_peer_of(address)
            || self.node.is_banned(address.socket_addr().ip(), now)
    }

    /// Dials `addr` on a task of its own, which reports the connection or the failure.
    /// `failures` is how many dials of the address failed before this one.
    fn spawn_dial(&self, addr: SocketAddr, failures: u32) {
        let chain_id = self.config.chain_id;
        let timeout = self.config.dial_timeout;
        let links_tx = self.links_tx.clone();
        tokio::spawn(async move {
            let event = match dial(addr, chain_id, timeout).await {
                Ok(link) => LinkEvent::Ready(Box::new(link)),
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

    /// A connection was accepted. Whether it may stay (its IP is not banned, and the caps on
    /// connections leave room, if need be by closing another inbound connection) is decided
    /// here, before a byte is read from it; only then does a task wait for its preamble and
    /// exchange keys with it. The connection holds its place from here on, so the number of
    /// tasks waiting on strangers is bounded by the caps.
    fn on_inbound(&mut self, stream: TcpStream, addr: SocketAddr) {
        let now = now_secs();
        if self.node.is_banned(addr.ip(), now) {
            debug!(target: "net::service", %addr, "inbound refused");
            self.discovery_stats.record_inbound_refused();
            return;
        }
        if self.manager.is_refused_by_inbound_cap_alone(addr) {
            self.evict_inbound();
        }
        if !self.manager.accept_inbound(addr) {
            debug!(target: "net::service", %addr, "inbound refused");
            self.discovery_stats.record_inbound_refused();
            return;
        }
        let chain_id = self.config.chain_id;
        let accept_timeout = self.config.accept_timeout;
        let links_tx = self.links_tx.clone();
        let task = tokio::spawn(async move {
            let event = match accept_peer(stream, addr, chain_id, accept_timeout).await {
                Ok(link) => LinkEvent::Ready(Box::new(link)),
                Err(error) => {
                    debug!(target: "net::service", %addr, %error, "inbound refused at its preamble or key exchange");
                    LinkEvent::InboundFailed { addr }
                }
            };
            let _ = links_tx.send(event).await;
        });
        self.awaited_inbound.insert(
            addr,
            AwaitedInbound {
                accepted_at: Instant::now(),
                task,
            },
        );
    }

    /// Closes one inbound connection to make room for a new one, if one may be closed
    /// (design §1.4): of a peer, or one whose preamble or key exchange is awaited.
    fn evict_inbound(&mut self) {
        let mut candidates: Vec<EvictionCandidate> = self
            .peers
            .iter()
            .filter(|(_, connected)| connected.direction == Direction::Inbound)
            .map(|(peer, connected)| EvictionCandidate {
                addr: connected.addr,
                group_place: self
                    .address_book
                    .group_place(PeerAddress::new(connected.addr)),
                connected_at: connected.connected_at,
                min_ping: connected.min_ping,
                last_novel_tx: connected.last_novel_tx,
                last_novel_block: connected.last_novel_block,
                relay_txs: self.node.peer(*peer).and_then(|peer| peer.relay_txs),
            })
            .chain(
                self.awaited_inbound
                    .iter()
                    .map(|(addr, awaited)| EvictionCandidate {
                        addr: *addr,
                        group_place: self.address_book.group_place(PeerAddress::new(*addr)),
                        connected_at: awaited.accepted_at,
                        min_ping: None,
                        last_novel_tx: None,
                        last_novel_block: None,
                        relay_txs: None,
                    }),
            )
            .collect();
        // In the order of the addresses, not the maps', so that the same connections give
        // the same choice.
        candidates.sort_unstable_by_key(|candidate| candidate.addr);
        let Some(addr) = select_to_evict(candidates) else {
            return;
        };
        info!(target: "net::service", %addr, "closing an inbound connection for a new one");
        if let Some(awaited) = self.awaited_inbound.remove(&addr) {
            awaited.task.abort();
            self.manager.disconnected(addr, now_secs());
        } else if let Some(peer) = self
            .peers
            .iter()
            .find(|(_, connected)| connected.addr == addr)
            .map(|(peer, _)| *peer)
        {
            self.drop_peer(peer);
        }
    }

    fn handle_link_event(&mut self, event: LinkEvent) {
        let now = now_secs();
        match event {
            LinkEvent::Ready(link) => {
                let connected_at = match link.direction {
                    Direction::Outbound => {
                        self.manager.dial_succeeded(link.addr);
                        Instant::now()
                    }
                    Direction::Inbound => match self.awaited_inbound.remove(&link.addr) {
                        // A connection is as old as when the node accepted it.
                        Some(awaited) => awaited.accepted_at,
                        // The connection was closed for another while its task was ending,
                        // and its slot is given away: dropping the link closes it.
                        None => return,
                    },
                };
                self.register(*link, connected_at);
            }
            LinkEvent::DialFailed { addr, failures } => {
                // Once at the first failure, then once a minute at the static interval.
                if self.manager.is_static_peer(addr)
                    && (failures == 1 || failures % STATIC_PEER_WARN_EVERY == 0)
                {
                    warn!(target: "net::service", %addr, attempts = failures, "configured peer unreachable");
                }
                self.discovery_stats
                    .record_dial_failed(self.manager.dial_kind(addr));
                self.address_book
                    .mark_attempt(PeerAddress::new(addr), AttemptOutcome::Failed, now);
                self.manager.dial_failed(addr, now, failures)
            }
            // Unless the connection was closed for another, which gave its slot away.
            LinkEvent::InboundFailed { addr } => {
                if self.awaited_inbound.remove(&addr).is_some() {
                    self.manager.disconnected(addr, now);
                }
            }
        }
    }

    /// Spawns the tasks of a connected peer (a reader, a gate and a writer) and tells the node.
    /// `connected_at` is when the connection was made: for one the node accepted, when it
    /// accepted it, before the preamble and the key exchange.
    fn register(&mut self, link: PeerLink, connected_at: Instant) {
        // The handshake's number must be one no peer can guess, so without the system's
        // random numbers there is no connection.
        let connection_nonce = match getrandom::u64() {
            Ok(random) => ConnectionNonce(random),
            Err(error) => {
                error!(target: "net::service", addr = %link.addr, %error, "no random number for a connection: closing it");
                self.manager.disconnected(link.addr, now_secs());
                return;
            }
        };
        let peer = PeerId(self.next_peer_id);
        self.next_peer_id += 1;
        let is_feeler = link.direction == Direction::Outbound && self.manager.is_feeler(link.addr);
        let is_blocks_only =
            link.direction == Direction::Outbound && self.manager.is_blocks_only(link.addr);
        let registered_at = Instant::now();
        let address_exchange = if is_blocks_only {
            AddressExchange::without_addresses(registered_at)
        } else {
            AddressExchange::new(link.direction, registered_at)
        };
        let (reader, writer) = tokio::io::split(link.stream);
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
                direction: link.direction,
                connected_at,
                is_feeler,
                is_marked_good: false,
                send_queue: send_queue_tx,
                send_load,
                tasks,
                ping_in_flight: None,
                last_ping: registered_at,
                min_ping: None,
                last_novel_tx: None,
                last_novel_block: None,
                address_exchange,
                observed_own_address: None,
            },
        );
        debug!(target: "net::service", %peer, addr = %link.addr, direction = ?link.direction, "connected");
        // A feeler is no peer: subscribers are told of neither its connection nor its end.
        if !is_feeler {
            let _ = self.events.send(NodeEvent::PeerConnected {
                peer,
                addr: link.addr,
                direction: link.direction,
                session_value: link.session_value,
            });
        }
        let now = now_secs();
        if is_feeler {
            self.node
                .feeler_connected(peer, link.addr, connection_nonce, now);
        } else if is_blocks_only {
            self.node
                .blocks_only_peer_connected(peer, link.addr, connection_nonce, now);
        } else {
            self.node
                .peer_connected(peer, link.addr, link.direction, connection_nonce, now);
        }
    }

    /// Answers a `Ping` from a peer whose handshake is done and takes its `Pong`. Returns
    /// whether `message` was one of the two from such a peer: the node gets every other
    /// message, and those of a peer that has not sent its handshake, which it disconnects.
    fn handle_keepalive(&mut self, peer: PeerId, message: &Message) -> bool {
        if !self.is_handshaken(peer) {
            return false;
        }
        match message {
            Message::Ping(nonce) => {
                self.queue_or_drop(peer, &Message::Pong(*nonce));
                true
            }
            Message::Pong(nonce) => {
                // A `Pong` of another number answers no `Ping` of ours: the one in flight
                // still waits.
                if let Some(connected) = self.peers.get_mut(&peer)
                    && connected.ping_in_flight == Some(*nonce)
                {
                    connected.ping_in_flight = None;
                    connected.record_ping(connected.last_ping.elapsed());
                }
                true
            }
            _ => false,
        }
    }

    /// Sends a `Ping` to each peer whose handshake is done, that has none in flight and that
    /// was sent none for `ping_interval`, and closes the connection of a peer that left one
    /// unanswered for `ping_timeout`.
    fn ping_peers(&mut self) {
        let ServiceConfig {
            ping_interval,
            ping_timeout,
            ..
        } = self.config;
        let mut silent_peers = Vec::new();
        let mut due_peers = Vec::new();
        for (peer, connected) in &self.peers {
            let since_last_ping = connected.last_ping.elapsed();
            match connected.ping_in_flight {
                Some(_) if since_last_ping >= ping_timeout => silent_peers.push(*peer),
                Some(_) => {}
                None if since_last_ping >= ping_interval && self.is_handshaken(*peer) => {
                    due_peers.push(*peer);
                }
                None => {}
            }
        }
        // In the order of the peers' numbers, not the map's, so that the same state gives the
        // same order of events and log lines.
        silent_peers.sort_unstable();
        due_peers.sort_unstable();
        for peer in silent_peers {
            info!(target: "net::service", %peer, "no answer to a ping, dropping peer");
            self.drop_peer(peer);
        }
        for peer in due_peers {
            // A number the peer cannot guess, so that it answers only a `Ping` it received.
            let nonce = match getrandom::u64() {
                Ok(random) => PingNonce(random),
                Err(error) => {
                    error!(target: "net::service", %peer, %error, "no random number for a ping: none sent");
                    continue;
                }
            };
            if let Some(connected) = self.peers.get_mut(&peer) {
                connected.ping_in_flight = Some(nonce);
                connected.last_ping = Instant::now();
            }
            self.queue_or_drop(peer, &Message::Ping(nonce));
        }
    }

    /// Sends `peer` the node's one `GetAddr`, once its handshake is done, if the node dialed
    /// it (design §1.5).
    fn ask_for_addresses(&mut self, peer: PeerId) {
        if self.is_handshaken(peer)
            && let Some(connected) = self.peers.get_mut(&peer)
            && connected.address_exchange.take_question()
        {
            self.queue_or_drop(peer, &Message::GetAddr);
        }
    }

    /// Answers a `GetAddr` from a peer whose handshake is done, and records the addresses of
    /// its `Addr` that the node takes and queues those that are news to forward to other
    /// peers (design §1.5). Returns whether `message` was one of the two from such a
    /// peer: the node gets every other message, and those of a peer that has not sent its
    /// handshake, which it disconnects.
    fn handle_address_message(&mut self, peer: PeerId, message: &Message) -> bool {
        if !self.is_handshaken(peer) {
            return false;
        }
        let Some(connected) = self.peers.get_mut(&peer) else {
            return false;
        };
        match message {
            Message::GetAddr => {
                if connected.address_exchange.take_answer() {
                    let answer = Self::address_answer(
                        &self.address_book,
                        &mut self.address_answer_cache,
                        self.config.address_policy,
                        Instant::now(),
                    );
                    match answer {
                        Ok(addresses) => {
                            connected
                                .address_exchange
                                .note_addresses_answered(&addresses);
                            self.tell_addresses(peer, addresses);
                        }
                        Err(error) => {
                            error!(target: "net::service", %peer, %error, "no random numbers to choose addresses with: none told");
                        }
                    }
                }
                true
            }
            Message::Addr(addresses) => {
                let num_taken = connected
                    .address_exchange
                    .take_addresses(addresses.len(), Instant::now());
                let taken_addresses = addresses
                    .get(..num_taken)
                    .expect("no more addresses are taken than the message holds");
                let is_news = connected.address_exchange.note_addresses_told(addresses);
                let source = PeerAddress::new(connected.addr);
                let now = now_secs();
                let mut num_added = 0_usize;
                for seen in taken_addresses {
                    let random = match getrandom::u64() {
                        Ok(random) => random,
                        Err(error) => {
                            error!(target: "net::service", %peer, %error, "no random number to record an address with: the rest are left out");
                            break;
                        }
                    };
                    let report = AddressReport {
                        address: seen.address,
                        last_seen: seen.last_seen,
                        source,
                        time_penalty_secs: RELAYED_ADDRESS_PENALTY_SECS,
                    };
                    // An address the book holds may take one more of its slots, and is not new.
                    let is_new = !self.address_book.contains(seen.address);
                    if self.address_book.add(report, now, random) && is_new {
                        // A log field and a metric.
                        num_added += 1;
                    }
                }
                debug!(target: "net::service", %peer, num_received = addresses.len(), num_taken, num_added, is_news, "addresses from a peer");
                self.discovery_stats.record_addresses_received(
                    addresses.len(),
                    num_taken,
                    num_added,
                );
                if is_news {
                    self.queue_news_to_forward(peer, taken_addresses, now);
                }
                true
            }
            _ => false,
        }
    }

    /// The addresses to answer a peer's `GetAddr` with at `now` (design §1.5): the answer
    /// `cache` keeps, or, if it keeps none, a new choice among the addresses of `book`,
    /// which `cache` keeps from then on if `policy` has answers kept
    /// ([`AddressPolicy::keeps_address_answer`]) and the choice is not empty: after an
    /// empty one the next peer to ask has a new choice made. An error if the system gave no
    /// random number: nothing is told then, and nothing kept.
    fn address_answer(
        book: &AddressBook,
        cache: &mut AddressAnswerCache,
        policy: AddressPolicy,
        now: Instant,
    ) -> Result<Vec<SeenAddress>, getrandom::Error> {
        if let Some(kept_addresses) = cache.answer_at(now) {
            return Ok(kept_addresses.to_vec());
        }
        let addresses = with_system_random(|mut random| {
            book.addresses_to_share(MAX_ADDRESSES_PER_MESSAGE, now_secs(), &mut random)
        })?;
        if policy.keeps_address_answer() {
            cache.keep(addresses.clone(), now, getrandom::u64()?);
        }
        Ok(addresses)
    }

    /// Queues the fresh ones of `addresses`, which `source_peer` told the node unasked at
    /// `now`, to forward to the peers the address book chooses for each (design §1.5): among
    /// the other peers that are forwarded addresses and whose handshake is done.
    fn queue_news_to_forward(&mut self, source_peer: PeerId, addresses: &[SeenAddress], now: u64) {
        let is_fresh = |seen: &&SeenAddress| is_fresh_to_forward(seen.last_seen, now);
        if !addresses.iter().any(|seen| is_fresh(&seen)) {
            return;
        }
        let peer_numbers: Vec<u64> = self
            .peers
            .iter()
            .filter(|(peer, connected)| {
                **peer != source_peer
                    && connected.address_exchange.is_forwarded_to()
                    && self.is_handshaken(**peer)
            })
            .map(|(peer, _)| peer.0)
            .collect();
        for seen in addresses.iter().filter(is_fresh) {
            let chosen_peers = self.address_book.peers_to_forward_to(
                seen.address,
                now,
                peer_numbers.iter().copied(),
            );
            for peer_number in chosen_peers {
                // Chooses the address that gives way in a full queue.
                let random = match getrandom::u64() {
                    Ok(random) => random,
                    Err(error) => {
                        error!(target: "net::service", %error, "no random number to queue an address with: not forwarded");
                        continue;
                    }
                };
                if let Some(connected) = self.peers.get_mut(&PeerId(peer_number)) {
                    connected.address_exchange.queue_to_forward(*seen, random);
                }
            }
        }
    }

    /// Queues the node's own address to each peer whose announcement is due, to go with the
    /// peer's next `Addr` of forwarded addresses, and draws the time of the next announcement
    /// (design §1.5). A peer for which the node has no address of its own is told none, and
    /// its next announcement waits as any other.
    fn announce_own_address(&mut self) {
        let now = Instant::now();
        let mean_delay = self.config.self_announcement_interval;
        let due_peers = self.handshaken_peers_in_order(|address_exchange| {
            address_exchange.is_announcement_due(now)
        });
        for peer in due_peers {
            // The delay to the next announcement, and the address that gives way in a full
            // queue.
            let (delay_random, queue_random) = match two_random_numbers() {
                Ok(random_numbers) => random_numbers,
                Err(error) => {
                    error!(target: "net::service", %peer, %error, "no random numbers to announce the node's address with: tried again next tick");
                    continue;
                }
            };
            let own_address = self.own_address_for(peer);
            let Some(connected) = self.peers.get_mut(&peer) else {
                continue;
            };
            let delay_to_next = forward_delay(mean_delay, delay_random);
            let Some(address) = own_address else {
                connected
                    .address_exchange
                    .put_off_announcement(now, delay_to_next);
                continue;
            };
            connected
                .address_exchange
                .note_announcement(now, delay_to_next);
            let announced = SeenAddress {
                address,
                last_seen: now_secs(),
            };
            if connected
                .address_exchange
                .queue_to_forward(announced, queue_random)
            {
                self.discovery_stats.record_self_announcement();
            }
        }
    }

    /// Whether the handshake of `peer` is done.
    fn is_handshaken(&self, peer: PeerId) -> bool {
        self.node.peer(peer).is_some_and(Peer::is_handshaken)
    }

    /// The peers whose handshake is done and whose address exchange `is_due` holds of, in the
    /// order of their numbers, as the pings are, so that a tick treats them in one order.
    fn handshaken_peers_in_order(&self, is_due: impl Fn(&AddressExchange) -> bool) -> Vec<PeerId> {
        let mut due_peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(peer, connected)| {
                is_due(&connected.address_exchange) && self.is_handshaken(**peer)
            })
            .map(|(peer, _)| *peer)
            .collect();
        due_peers.sort_unstable();
        due_peers
    }

    /// The node's own address to announce to `peer`, or `None` if it has none for that peer:
    /// the address the peer's handshake said it sees the node at, if the node listens and its
    /// address policy takes the address. A peer that dialed the node sees the address it
    /// dialed. One the node dialed sees the port the node dialed from, so the node announces
    /// that address at the port it listens at, as Bitcoin Core does, if it listens on that
    /// IP version, and not on a loopback address alone while the peer sees it at another. The
    /// address comes from the peer and goes to no other peer.
    fn own_address_for(&self, peer: PeerId) -> Option<PeerAddress> {
        let listen_address = self.listen_address?;
        let connected = self.peers.get(&peer)?;
        let observed_own_address = connected.observed_own_address?;
        let own_address = match connected.direction {
            Direction::Inbound => observed_own_address,
            Direction::Outbound => observed_own_address.at_port_of(listen_address)?,
        };
        self.config
            .address_policy
            .accepts(own_address)
            .then_some(own_address)
    }

    /// Sends each peer whose time has come the addresses queued to forward to it, in one
    /// `Addr`, and draws the time of its next (design §1.5).
    fn send_forwarded_addresses(&mut self) {
        let now = Instant::now();
        let mean_delay = self.config.address_forward_interval;
        let due_peers =
            self.handshaken_peers_in_order(|address_exchange| address_exchange.is_forward_due(now));
        for peer in due_peers {
            // A local timer: without a random number the next `Addr` waits the mean.
            let delay_to_next =
                getrandom::u64().map_or(mean_delay, |random| forward_delay(mean_delay, random));
            let Some(connected) = self.peers.get_mut(&peer) else {
                continue;
            };
            let addresses = connected
                .address_exchange
                .take_addresses_to_forward(now, delay_to_next);
            if !addresses.is_empty() {
                self.tell_addresses(peer, addresses);
            }
        }
    }

    /// Queues `addresses` to `peer` in an `Addr` message, and counts them as sent unless
    /// [`Self::queue_or_drop`] finds the peer's queue full or the peer gone.
    fn tell_addresses(&mut self, peer: PeerId, addresses: Vec<SeenAddress>) {
        let num_addresses = addresses.len();
        if self.queue_or_drop(peer, &Message::Addr(addresses)) {
            self.discovery_stats.record_addresses_sent(num_addresses);
        }
    }

    /// Queues `message` to `peer`, and drops the peer as stalled, which the node scores, if
    /// its send queue is full. Returns `false` then, and for a peer that is gone. A queue whose
    /// writer has ended drops the message and gives `true` ([`ConnectedPeer::queue`]).
    fn queue_or_drop(&mut self, peer: PeerId, message: &Message) -> bool {
        let Some(connected) = self.peers.get(&peer) else {
            return false;
        };
        let is_queued = connected.queue(message);
        if !is_queued {
            warn!(target: "net::service", %peer, "send queue stalled, dropping peer");
            self.drop_faulted_peer(peer, DisconnectReason::SendQueueStalled);
        }
        is_queued
    }

    /// Closes the connection of a peer that is gone, and tells the node: a reader or writer
    /// task ended, or the peer left a `Ping` unanswered.
    fn drop_peer(&mut self, peer: PeerId) {
        if self.close_peer(peer) {
            self.node.peer_disconnected(peer, now_secs());
        }
    }

    /// Closes the connection of a peer at fault and has the node score it.
    fn drop_faulted_peer(&mut self, peer: PeerId, reason: DisconnectReason) {
        if self.close_peer(peer) {
            info!(target: "net::service", %peer, ?reason, "disconnecting");
            self.node.peer_faulted(peer, reason, now_secs());
        }
    }

    /// Closes a peer's connections; `false` if it was already closed.
    fn close_peer(&mut self, peer: PeerId) -> bool {
        let Some(connected) = self.peers.remove(&peer) else {
            return false;
        };
        let now = now_secs();
        // Asked before the manager forgets the connection.
        let dial_kind = self.manager.dial_kind(connected.addr);
        self.manager.disconnected(connected.addr, now);
        // A peer the node dialed that left before its handshake did not answer as a node of
        // this network does: the attempt failed.
        if connected.direction == Direction::Outbound && !connected.is_marked_good {
            self.discovery_stats.record_dial_failed(dial_kind);
            self.address_book.mark_attempt(
                PeerAddress::new(connected.addr),
                AttemptOutcome::Failed,
                now,
            );
        }
        let (addr, is_feeler) = (connected.addr, connected.is_feeler);
        connected.close();
        if !is_feeler {
            let _ = self.events.send(NodeEvent::PeerDisconnected { peer, addr });
        }
        true
    }

    /// Carries out what the node asked for.
    fn dispatch_actions(&mut self) {
        // Carrying one out can make more: a stalled peer is dropped and scored. Each further
        // round follows the removal of a peer, so the rounds end.
        loop {
            let actions = self.node.drain_actions();
            if actions.is_empty() {
                return;
            }
            for action in actions {
                match action {
                    Action::Send { peer, message } => {
                        self.queue_or_drop(peer, &message);
                    }
                    Action::Disconnect { peer, reason } => {
                        info!(target: "net::service", %peer, ?reason, "disconnecting");
                        self.close_peer(peer);
                    }
                    Action::Ban { peer, ip, until } => {
                        warn!(target: "net::service", %peer, %ip, until, "banning");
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
        let result = self.node.on_proof_verdict(check, verifies, now_secs());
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
/// A bulk message is a reply, and goes straight to the service, which handles it whatever is
/// queued to the peer. The reader reads nothing more until then, so the node holds one bulk
/// message of a peer at a time. A control message may be a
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
    let one_bulk_at_a_time = Arc::new(Semaphore::new(1));
    let mut bulk_permit = next_permit(&one_bulk_at_a_time).await;
    loop {
        match read_message(&mut reader).await {
            Ok((message, frame_bytes)) => {
                message_stats.record_received(message.kind(), frame_bytes);
                match message.channel() {
                    Channel::Bulk => {
                        if inbound
                            .send(Inbound::Message(peer, Box::new(message), bulk_permit))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        // Nothing more is read until the service has handled this message.
                        bulk_permit = next_permit(&one_bulk_at_a_time).await;
                    }
                    Channel::Control => {
                        if !backlog.try_add(frame_bytes) {
                            warn!(target: "net::service", %peer, "peer is too far ahead of what it reads, dropping it");
                            let _ = inbound
                                .send(Inbound::Faulted(peer, DisconnectReason::SendQueueStalled))
                                .await;
                            return;
                        }
                        if gate
                            .send(Backlogged::Message(Box::new(message), frame_bytes))
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
            Err(error) => {
                debug!(target: "net::service", %peer, %error, "read ended");
                let ended = match error {
                    FrameError::Io(_) => Backlogged::Closed,
                    FrameError::TooLong { .. } | FrameError::BadMagic | FrameError::Decode(_) => {
                        Backlogged::Malformed
                    }
                };
                // Queued before the end is told: a gate that stops waiting for room finds it.
                let _ = gate.send(ended);
                send_load.end();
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
            Backlogged::Message(message, frame_bytes) => {
                let being_handled = next_permit(&one_at_a_time).await;
                if !send_load.wait_for_room().await {
                    // The messages left cannot be answered.
                    let _ = inbound.send(end_of_connection(peer, &mut backlogged)).await;
                    return;
                }
                backlog.remove(frame_bytes);
                if inbound
                    .send(Inbound::Message(peer, message, being_handled))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Backlogged::Closed => {
                let _ = inbound.send(end_of_connection(peer, &mut backlogged)).await;
                return;
            }
            Backlogged::Malformed => {
                let _ = inbound
                    .send(Inbound::Faulted(peer, DisconnectReason::MalformedMessage))
                    .await;
                return;
            }
        }
    }
}

/// The permit for one more message, once the service has released the one before.
async fn next_permit(one_at_a_time: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    Arc::clone(one_at_a_time)
        .acquire_owned()
        .await
        .expect("the calling task holds the semaphore and never closes it")
}

/// How a gate reports the end of a connection. A frame that no correct peer sends may wait
/// behind what ended it, and is the peer's fault all the same.
fn end_of_connection(
    peer: PeerId,
    backlogged: &mut mpsc::UnboundedReceiver<Backlogged>,
) -> Inbound {
    while let Ok(left) = backlogged.try_recv() {
        if matches!(left, Backlogged::Malformed) {
            return Inbound::Faulted(peer, DisconnectReason::MalformedMessage);
        }
    }
    Inbound::Gone(peer)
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
        if let Err(error) = write_frame(&mut writer, &outgoing.frame).await {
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
