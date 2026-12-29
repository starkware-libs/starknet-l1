//! What the node remembers about each connected peer, and the transaction requests in flight
//! (design §5.2: `in_flight`, `known_inventory`; §3.5: per-peer sync state).

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::net::IpAddr;

use crate::block::BlockHeader;
use crate::hash::{BlockHash, Digest, TxHash};
use crate::message::Message;
use crate::recent::RecentSet;
use crate::storage::StoredHeader;
use crate::tx_list_entry::TxListEntry;
use crate::units::{ConnectionNonce, PeerId, ProtocolVersion};
use starknet_pq_pow::work::Work;

/// Who opened the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Inbound,
    Outbound,
}

/// How many peers a node is connected to, by who opened the connection. A peer is counted
/// from the moment its connection is up, before its handshake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerCounts {
    pub num_inbound: usize,
    pub num_outbound: usize,
}

/// The kinds of reply. A node sends one reply message for each request message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyKind {
    Txs,
    Headers,
    BlockTxHashes,
    Bodies,
    ProvenRanges,
    RangeDigests,
}

const NUM_REPLY_KINDS: usize = ReplyKind::RangeDigests as usize + 1;

impl ReplyKind {
    /// The reply `message` asks for, if it is a request.
    pub const fn asked_by(message: &Message) -> Option<Self> {
        match message {
            Message::GetTxs(_) | Message::GetListedTxs(_) => Some(Self::Txs),
            Message::GetHeaders(_) => Some(Self::Headers),
            Message::GetBlockTxHashes(_) => Some(Self::BlockTxHashes),
            Message::GetBodies(_) => Some(Self::Bodies),
            Message::GetProvenRanges(_) => Some(Self::ProvenRanges),
            Message::GetRangeDigests(_) => Some(Self::RangeDigests),
            _ => None,
        }
    }

    /// The kind of `message`, if it is a reply.
    pub const fn of(message: &Message) -> Option<Self> {
        match message {
            Message::Txs(_) => Some(Self::Txs),
            Message::Headers(_) => Some(Self::Headers),
            Message::BlockTxHashes(_) => Some(Self::BlockTxHashes),
            Message::Bodies(_) => Some(Self::Bodies),
            Message::ProvenRanges(_) => Some(Self::ProvenRanges),
            Message::RangeDigests(_) => Some(Self::RangeDigests),
            _ => None,
        }
    }
}

/// What a connection carries. A connection a peer opened carries everything; the node decides
/// for one it opened (design §1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionKind {
    /// Blocks, transactions and whatever else the peers exchange.
    FullRelay,
    /// Blocks alone: the node tells the peer it wants no transaction announcements, sends it
    /// none, and takes none from it.
    BlocksOnly,
    /// Nothing: the node opened the connection only to test the peer's address, and the
    /// caller closes it once the peer's `Handshake` is taken. The node starts no sync with
    /// the peer and announces it no transaction.
    Feeler,
}

/// A connected peer.
#[derive(Debug)]
pub struct Peer {
    pub ip: IpAddr,
    pub direction: Direction,
    /// Seconds since the Unix epoch at which the connection came up.
    pub connected_at: u64,
    /// What the peer announced while it was new ([`Self::is_new`]), for the node to ask it
    /// for once it is not.
    pub held_announces: Vec<TxHash>,
    /// The number in the `Handshake` the node sent the peer.
    pub connection_nonce: ConnectionNonce,
    /// Seconds since the Unix epoch by which the peer's `Handshake` must arrive. Read only
    /// until it does.
    pub handshake_deadline: u64,
    /// Whether the peer wants transaction announcements (a pool peer). Set by its `Handshake`;
    /// `None` until then.
    pub relay_txs: Option<bool>,
    /// What the connection carries, which the node decides for one it opened.
    pub kind: ConnectionKind,
    /// The protocol version the peer announced in its `Handshake`; `None` until then.
    pub version: Option<ProtocolVersion>,
    pub claimed_head: Option<BlockHash>,
    /// The total work the peer claimed in its `Handshake`.
    pub claimed_work: Work,
    /// Transaction and block hashes the peer has, or was sent.
    pub known_inventory: RecentSet<Digest>,
    /// A `GetHeaders` awaits its reply.
    pub headers_in_flight: bool,
    /// The block the header sync under way was asked up to, which every further request of it
    /// names again: a side branch is served only to a request that names its end (design
    /// §3.3). `None` for a sync of the peer's chain.
    pub headers_stop_hash: Option<BlockHash>,
    /// Seconds since the Unix epoch by which the `GetHeaders` in flight must be answered.
    /// Read only while `headers_in_flight`.
    pub headers_deadline: u64,
    /// The next headers page waits for pending blocks from this peer to drain (design §3.8).
    pub headers_paused: bool,
    /// The last `Headers` reply was shorter than the maximum: its head is known.
    pub headers_synced: bool,
    /// The total work at the last header of the last page of the listing under way that asked
    /// for another. In a listing of the peer's chain, a full page of held headers must end at
    /// more, or it ends the listing; one asked up to a block does not read it. Zero when a
    /// listing starts.
    pub headers_listed_work: Work,
    /// The most work any header received from this peer represents.
    pub best_header_work: Work,
    /// The last header received from this peer, with its height and work: where a header
    /// sync resumes, and the parent the next page must link to.
    pub last_header: Option<StoredHeader>,
    /// Headers from this peer's header sync, checked for links and proof of work (design §3.5
    /// step 1), whose transaction lists are still to be requested, in chain order (step 4).
    pub header_queue: VecDeque<StoredHeader>,
    /// The work of the node's chain when `header_queue` was last cleared of the headers of
    /// chains with less (design §3.5 step 4): the queue is looked through again only once the
    /// chain has more, or once a reply lacked a list and the headers asked for are put back
    /// (`tx_lists_not_found`), which sets this to zero.
    pub header_queue_pruned_at_work: Work,
    /// Headers whose transaction lists were requested with `GetBlockTxHashes`, in chain order.
    pub tx_hashes_in_flight: VecDeque<StoredHeader>,
    /// Seconds since the Unix epoch by which the `GetBlockTxHashes` in flight must be answered.
    /// Read only while `tx_hashes_in_flight` is not empty.
    pub tx_hashes_deadline: u64,
    /// Seconds since the Unix epoch before which no `GetBlockTxHashes` is sent to the peer: it
    /// lacked a list it was asked for, which a peer that relayed the header may still be
    /// fetching itself (design §3.5 step 4). Zero while no request waits.
    pub tx_lists_retry_at: u64,
    /// The last header of the chain the peer last listed as its own, one it validated (design
    /// §3.3): not of a listing asked up to a block, which may be of headers alone. `None`
    /// until it listed one.
    pub listed_tip: Option<BlockHash>,
    /// The timestamp, in seconds since the Unix epoch, of the highest block the peer pruned, by
    /// the lists it lacked (design §3.5 step 4): it is asked for no list of a block stamped then
    /// or earlier. Timestamps grow along a chain, so these are the blocks up to that one, and
    /// not the newer blocks of a fork from below it. `None` until it lacked one.
    pub pruned_through_timestamp: Option<u64>,
    /// Pending blocks from this peer's sync whose transactions are still to be requested, in
    /// chain order.
    pub sync_queue: VecDeque<BlockHash>,
    /// Blocks from `sync_queue` whose transactions were requested.
    pub sync_in_flight: BTreeSet<BlockHash>,
    /// The peer announced a block that hangs from headers the node does not hold while the
    /// node synced an interval (design §8.5): it is synced from once that sync ends, whatever
    /// work its `Handshake` claimed, until a sync by signatures with it starts. An interval it
    /// is asked for does not clear it, since it may decline.
    pub announced_during_interval: bool,
    /// The bad points of this connection's minor faults, halved as the scores per IP are. It
    /// tells this connection from others at its address.
    pub bad_points: u8,
    /// The requests sent on this connection that no reply has come for, by [`ReplyKind`]. One
    /// the node has given up on still counts, so that a late reply is no second fault.
    replies_owed: [u32; NUM_REPLY_KINDS],
    /// Transactions the peer announced that are not asked for yet, in the order they came to
    /// wait:
    /// the node has `max_tx_requests_in_flight_per_peer` requests with the peer already
    /// (design §4.3). At most `max_tx_announces_tracked_per_peer`, with those requests.
    pub waiting_tx_announces: WaitingTxAnnounces,
    /// The entries of the node's `delayed_requests` this peer is an announcer of.
    pub num_delayed_tx_announces: usize,
}

impl Peer {
    /// Records a request whose reply is of `kind`.
    pub fn expect_reply(&mut self, kind: ReplyKind) {
        let owed = &mut self.replies_owed[kind as usize];
        // A local bound: saturating can only score a reply, never stall a request.
        *owed = owed.saturating_add(1);
    }

    /// Takes a reply of `kind` off the requests sent. Returns `false` if none asked for it.
    pub fn take_reply(&mut self, kind: ReplyKind) -> bool {
        let owed = &mut self.replies_owed[kind as usize];
        let asked = *owed > 0;
        *owed = owed.saturating_sub(1);
        asked
    }

    /// A peer whose connection is up, to which the node sends `connection_nonce` and whose
    /// `Handshake` it waits for until `handshake_deadline`.
    pub fn new(
        ip: IpAddr,
        direction: Direction,
        connected_at: u64,
        connection_nonce: ConnectionNonce,
        handshake_deadline: u64,
        inventory_capacity: usize,
    ) -> Self {
        Self {
            ip,
            direction,
            connected_at,
            held_announces: Vec::new(),
            connection_nonce,
            handshake_deadline,
            relay_txs: None,
            kind: ConnectionKind::FullRelay,
            version: None,
            claimed_head: None,
            claimed_work: Work::ZERO,
            known_inventory: RecentSet::new(inventory_capacity),
            headers_in_flight: false,
            headers_stop_hash: None,
            headers_deadline: 0,
            headers_paused: false,
            headers_synced: false,
            headers_listed_work: Work::ZERO,
            best_header_work: Work::ZERO,
            last_header: None,
            header_queue: VecDeque::new(),
            header_queue_pruned_at_work: Work::ZERO,
            tx_hashes_in_flight: VecDeque::new(),
            tx_hashes_deadline: 0,
            tx_lists_retry_at: 0,
            listed_tip: None,
            pruned_through_timestamp: None,
            sync_queue: VecDeque::new(),
            sync_in_flight: BTreeSet::new(),
            announced_during_interval: false,
            bad_points: 0,
            replies_owed: [0; NUM_REPLY_KINDS],
            waiting_tx_announces: WaitingTxAnnounces::default(),
            num_delayed_tx_announces: 0,
        }
    }

    /// Whether the peer is new at `now`: it connected to this node at most `wait_secs` ago. A
    /// peer the node dialed is never new, and with `wait_secs` zero no peer is. The clock
    /// counts whole seconds, so the wait lasts more than `wait_secs` and less than one second
    /// longer.
    pub fn is_new(&self, now: u64, wait_secs: u64) -> bool {
        // The wait is a local timer, which decides no block and no state, so it may saturate.
        self.direction == Direction::Inbound
            && wait_secs > 0
            && now <= self.connected_at.saturating_add(wait_secs)
    }

    /// Whether the peer's `Handshake` was received.
    pub const fn is_handshaken(&self) -> bool {
        self.relay_txs.is_some()
    }

    /// Whether the peer's `Handshake` has not arrived and its deadline is `now` or earlier. A
    /// connection that says nothing holds a place another peer could have.
    pub const fn is_handshake_overdue(&self, now: u64) -> bool {
        !self.is_handshaken() && self.handshake_deadline <= now
    }

    /// Whether the peer keeps a transaction pool and the connection carries everything: it
    /// gets transaction announcements. Blocks and headers go to every peer alike (design
    /// §2.0).
    pub fn is_pool_peer(&self) -> bool {
        self.relay_txs == Some(true) && self.kind == ConnectionKind::FullRelay
    }

    /// Whether the peer owes a `Headers` or a `BlockTxHashes` reply whose deadline is `now` or
    /// earlier. A node waits for these replies before it produces blocks again, so a peer must not be
    /// able to withhold one forever.
    pub fn is_sync_reply_overdue(&self, now: u64) -> bool {
        (self.headers_in_flight && self.headers_deadline <= now)
            || (!self.tx_hashes_in_flight.is_empty() && self.tx_hashes_deadline <= now)
    }

    /// Whether a header sync or a block-by-block download from this peer is under way.
    pub fn is_syncing(&self) -> bool {
        self.headers_in_flight || self.has_blocks_to_fetch()
    }

    /// Whether a block is still to be fetched from this peer in its sync: the block of a
    /// header the peer gave, which the node checked, its proof of work included (design §3.5
    /// step 1). A `GetHeaders` in flight alone is none: the node sends it on the work a
    /// `Handshake` claims, which nothing has checked.
    pub(crate) fn has_blocks_to_fetch(&self) -> bool {
        self.headers_paused
            || !self.header_queue.is_empty()
            || !self.tx_hashes_in_flight.is_empty()
            || !self.sync_queue.is_empty()
            || !self.sync_in_flight.is_empty()
    }

    /// Whether the peer pruned the block of `header`, by the lists it lacked.
    pub(crate) fn has_pruned(&self, header: &BlockHeader) -> bool {
        Some(header.timestamp) <= self.pruned_through_timestamp
    }

    /// Whether the peer pruned the block of the first header queued for its list: the queue
    /// waits until another peer gives that block.
    pub(crate) fn pruned_first_queued(&self) -> bool {
        self.header_queue
            .front()
            .is_some_and(|queued| self.has_pruned(&queued.header))
    }

    /// Whether the blocks still to be fetched from this peer wait for one the peer pruned: it is
    /// asked for none, though a `GetHeaders` may be in flight.
    pub(crate) fn waits_for_a_pruned_block(&self) -> bool {
        self.pruned_first_queued()
            && self.tx_hashes_in_flight.is_empty()
            && self.sync_queue.is_empty()
            && self.sync_in_flight.is_empty()
    }

    /// Whether a sync from this peer is under way ([`Self::is_syncing`]) that the peer itself
    /// can move on: not one that only waits for a block the peer pruned.
    pub(crate) fn is_sync_moving(&self) -> bool {
        self.headers_in_flight || (self.has_blocks_to_fetch() && !self.waits_for_a_pruned_block())
    }

    /// The first header queued for its list, the one a wait before the next request is for.
    pub(crate) fn first_queued(&self) -> Option<BlockHash> {
        self.header_queue.front().map(|queued| queued.header.hash())
    }

    /// Ends the wait before the lists are asked for again if the first header queued is no
    /// longer `first_before`: the wait was for that header's list, and goes with it.
    pub(crate) fn end_wait_if_first_queued_changed(&mut self, first_before: Option<BlockHash>) {
        if self.first_queued() != first_before {
            self.tx_lists_retry_at = 0;
        }
    }

    /// Drop this peer's queued headers and the transaction requests tied to them.
    pub(crate) fn abandon_header_queue(&mut self) {
        self.header_queue.clear();
        self.tx_hashes_in_flight.clear();
        self.tx_lists_retry_at = 0;
        self.headers_paused = false;
        self.last_header = None;
    }

    /// The peer is asked for `tx_hash` or has a delayed request for it, which counts toward
    /// what the node remembers of it: the transaction no longer waits for a request with the
    /// peer too, where it would count twice.
    pub fn stop_waiting(&mut self, tx_hash: TxHash) {
        self.waiting_tx_announces.remove(&tx_hash);
    }
}

/// A transaction requested from a peer, with the other announcers to fall back on (design
/// §5.3 E10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InFlightRequest {
    /// Changed only through [`InFlightRequests::ask_instead`], which counts the requests of
    /// each peer.
    asked: PeerId,
    pub fallbacks: VecDeque<PeerId>,
    /// Seconds since the Unix epoch after which the request is considered lost.
    pub deadline: u64,
    /// The copy asked of `asked`: the one signed by this entry's keys, asked with
    /// `GetListedTxs`, or `None` for any copy, asked with `GetTxs` (design §4.5 step 5).
    pub entry: Option<TxListEntry>,
    /// The entries `asked` answered without a copy, so that it is not asked for them again.
    /// Emptied when the request moves to a fallback.
    pub declined: Vec<TxListEntry>,
    /// The peers that announced the transaction while this request was in flight. One that
    /// only has a block listing it has not said that it holds it.
    pub announcers: Vec<PeerId>,
}

impl InFlightRequest {
    pub fn new(asked: PeerId, deadline: u64, entry: Option<TxListEntry>) -> Self {
        Self {
            asked,
            fallbacks: VecDeque::new(),
            deadline,
            entry,
            declined: Vec::new(),
            announcers: Vec::new(),
        }
    }

    /// Whether `asked` is asked for any copy of a transaction it announced. Failing to give
    /// it is a fault; a copy a block lists may not have reached the peer yet.
    pub fn is_for_an_announcement(&self) -> bool {
        self.entry.is_none() && self.announcers.contains(&self.asked)
    }

    /// Records that `peer` announced the transaction.
    pub fn add_announcer(&mut self, peer: PeerId) {
        if !self.announcers.contains(&peer) {
            self.announcers.push(peer);
        }
    }

    /// The peer the request is with.
    pub const fn asked(&self) -> PeerId {
        self.asked
    }

    /// Adds a fallback source, unless it is the asked peer or already listed.
    pub fn add_fallback(&mut self, peer: PeerId) {
        if peer != self.asked && !self.fallbacks.contains(&peer) {
            self.fallbacks.push_back(peer);
        }
    }

    /// Drops a peer from the fallbacks, e.g. because it disconnected.
    pub fn forget(&mut self, peer: PeerId) {
        self.fallbacks.retain(|fallback| *fallback != peer);
        self.announcers.retain(|announcer| *announcer != peer);
    }
}

/// The transactions a peer announced that wait to be asked of it, in the order they came to
/// wait (announced, or for an inbound peer their delay ended), each once: a peer that announces one again takes no second place.
#[derive(Debug, Default)]
pub struct WaitingTxAnnounces {
    queue: VecDeque<TxHash>,
    /// The transactions of `queue`, to find one without walking the queue.
    queued: HashSet<TxHash>,
}

impl WaitingTxAnnounces {
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn contains(&self, tx_hash: &TxHash) -> bool {
        self.queued.contains(tx_hash)
    }

    /// The transactions that wait, the first to wait first.
    pub fn iter(&self) -> impl Iterator<Item = &TxHash> {
        self.queue.iter()
    }

    /// Adds `tx_hash` at the end, unless it waits already.
    pub fn push(&mut self, tx_hash: TxHash) {
        let is_new = self.queued.insert(tx_hash);
        if is_new {
            self.queue.push_back(tx_hash);
        }
    }

    /// Takes `tx_hash` out wherever it waits, if it does. Walks the queue, which a limit of
    /// the node bounds (`max_tx_announces_tracked_per_peer`).
    pub fn remove(&mut self, tx_hash: &TxHash) {
        let was_queued = self.queued.remove(tx_hash);
        if was_queued {
            self.queue.retain(|queued| queued != tx_hash);
        }
    }

    /// Takes the first `num_taken` out, or all of them if there are fewer.
    pub fn take_first(&mut self, num_taken: usize) -> Vec<TxHash> {
        let num_taken = num_taken.min(self.queue.len());
        let taken: Vec<TxHash> = self.queue.drain(..num_taken).collect();
        for tx_hash in &taken {
            self.queued.remove(tx_hash);
        }
        taken
    }
}

/// The transaction requests in flight, by transaction, with the number each peer is asked
/// for: what the limit on the requests in flight with one peer is held against.
#[derive(Debug, Default)]
pub struct InFlightRequests {
    requests: HashMap<TxHash, InFlightRequest>,
    /// Peer → the number of `requests` it is the asked peer of. A peer asked for none has no
    /// entry.
    num_asked: HashMap<PeerId, usize>,
}

impl InFlightRequests {
    pub fn get(&self, tx_hash: &TxHash) -> Option<&InFlightRequest> {
        self.requests.get(tx_hash)
    }

    pub fn get_mut(&mut self, tx_hash: &TxHash) -> Option<&mut InFlightRequest> {
        self.requests.get_mut(tx_hash)
    }

    pub fn contains_key(&self, tx_hash: &TxHash) -> bool {
        self.requests.contains_key(tx_hash)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&TxHash, &InFlightRequest)> {
        self.requests.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&TxHash, &mut InFlightRequest)> {
        self.requests.iter_mut()
    }

    /// The number of requests in flight with `peer`.
    pub fn num_asked_of(&self, peer: PeerId) -> usize {
        // A peer with no entry is asked for nothing.
        self.num_asked.get(&peer).copied().unwrap_or(0)
    }

    /// Puts `request` in flight for `tx_hash`, in place of the one in flight for it, if any.
    pub fn insert(&mut self, tx_hash: TxHash, request: InFlightRequest) {
        *self.num_asked.entry(request.asked).or_insert(0) += 1;
        if let Some(replaced) = self.requests.insert(tx_hash, request) {
            self.uncount(replaced.asked);
        }
    }

    pub fn remove(&mut self, tx_hash: &TxHash) -> Option<InFlightRequest> {
        let removed = self.requests.remove(tx_hash)?;
        self.uncount(removed.asked);
        Some(removed)
    }

    /// Moves the request for `tx_hash` to `peer`. Nothing changes if none is in flight.
    pub fn ask_instead(&mut self, tx_hash: &TxHash, peer: PeerId) {
        let Some(request) = self.requests.get_mut(tx_hash) else {
            return;
        };
        let previous = std::mem::replace(&mut request.asked, peer);
        *self.num_asked.entry(peer).or_insert(0) += 1;
        self.uncount(previous);
    }

    /// One request fewer is in flight with `peer`.
    fn uncount(&mut self, peer: PeerId) {
        let Entry::Occupied(mut num_asked) = self.num_asked.entry(peer) else {
            panic!("the asked peer of a request in flight is counted");
        };
        let num_left = num_asked
            .get()
            .checked_sub(1)
            .expect("a counted peer is asked for at least one transaction");
        if num_left == 0 {
            num_asked.remove();
        } else {
            *num_asked.get_mut() = num_left;
        }
    }
}

#[cfg(test)]
#[path = "peer_test.rs"]
mod peer_test;
