//! The connection manager (design §1.2): which discovered nodes to dial, slot refill, backoff
//! after failed dials and disconnects, the one feeler connection, which holds no slot, and
//! caps on inbound connections. It holds no bans: the node
//! does, and the service asks it. The design is reth's `PeersManager`, reduced to what Starknet L1
//! needs; without I/O, the service drives it.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};

use crate::discovery_stats::DialKind;

/// How long to wait before dialing an address again after a failed dial, by number of
/// failures: the first failure waits `low`, the second `medium`, the third `high`, then `max`.
/// All in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackoffDurations {
    pub low: u64,
    pub medium: u64,
    pub high: u64,
    pub max: u64,
}

impl Default for BackoffDurations {
    fn default() -> Self {
        Self {
            low: 30,
            medium: 3 * 60,
            high: 15 * 60,
            max: 60 * 60,
        }
    }
}

impl BackoffDurations {
    /// The wait after the `failures`-th consecutive failure.
    pub const fn for_failures(&self, failures: u32) -> u64 {
        match failures {
            0 | 1 => self.low,
            2 => self.medium,
            3 => self.high,
            _ => self.max,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerManagerConfig {
    /// Outbound connections to keep that carry everything: the design's "~8".
    /// A node whose chain's tip is stale may make one more
    /// ([`PeerManager::allow_extra_full_relay`]).
    pub max_outbound: usize,
    /// Outbound connections to keep beside those, for blocks alone, to addresses the address
    /// book chooses (Bitcoin Core's 2).
    pub max_blocks_only: usize,
    /// Inbound connections accepted at once (design §1.2, open: the value).
    pub max_inbound: usize,
    /// Inbound connections accepted at once from one IP address. A loopback address is exempt,
    /// so that a network on one machine is not held to it. Every pod of a cluster may reach a
    /// node of another cluster from the cluster's one NAT address, so the default leaves room
    /// for a cluster's producer, API node, transaction simulators, prover and syncer.
    pub max_inbound_per_ip: usize,
    pub backoff: BackoffDurations,
    /// Seconds before dialing a peer again after a disconnect (design §4.7,
    /// `reconnect_backoff`).
    pub reconnect_backoff_secs: u64,
    /// Consecutive failed dials after which a candidate is forgotten.
    pub max_dial_failures: u32,
    /// Seconds before dialing a static peer again after a failed dial or a disconnect.
    pub static_retry_secs: u64,
}

impl Default for PeerManagerConfig {
    fn default() -> Self {
        Self {
            max_outbound: 8,
            max_blocks_only: 2,
            max_inbound: 32,
            max_inbound_per_ip: 10,
            backoff: BackoffDurations::default(),
            reconnect_backoff_secs: 60,
            max_dial_failures: 8,
            static_retry_secs: 5,
        }
    }
}

/// What an outbound connection carries. One to a peer the node was given carries everything;
/// one to an address of the address book is of either kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutboundSlot {
    /// Blocks, transactions and addresses.
    FullRelay,
    /// Blocks alone.
    BlocksOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Candidate {
    failures: u32,
    /// Seconds since the Unix epoch before which the candidate is not dialed.
    retry_at: u64,
}

/// Tracks candidates, dials and connections by address.
#[derive(Debug)]
pub struct PeerManager {
    config: PeerManagerConfig,
    candidates: BTreeMap<SocketAddr, Candidate>,
    /// Addresses the operator named. They are dialed again at a short fixed interval for as
    /// long as they are not connected, and never forgotten: the operator knows the peer
    /// exists, and it may simply not be up yet.
    static_peers: BTreeSet<SocketAddr>,
    /// Static peers taken back while they were being dialed or connected: when the dial fails
    /// or the connection closes, the address is forgotten, not offered again.
    taken_back: BTreeSet<SocketAddr>,
    dialing: BTreeSet<SocketAddr>,
    outbound: BTreeSet<SocketAddr>,
    inbound: BTreeSet<SocketAddr>,
    /// The addresses being dialed or connected that the caller's address book chose
    /// ([`Self::start_book_dial`]). The book says when to try one again, so a failed dial or
    /// a closed connection makes none a candidate.
    from_book: BTreeSet<SocketAddr>,
    /// The address of the feeler connection being dialed or open ([`Self::start_feeler`]). It
    /// is in no other set of connections or dials, and holds no outbound slot.
    feeler: Option<SocketAddr>,
    /// The addresses being dialed or connected for blocks alone ([`OutboundSlot::BlocksOnly`]).
    /// They are among the dialing and the outbound, and hold none of the outbound slots that
    /// carry everything.
    blocks_only: BTreeSet<SocketAddr>,
    /// Whether one more outbound connection that carries everything may be made than
    /// `max_outbound` ([`Self::allow_extra_full_relay`]).
    allows_extra_full_relay: bool,
}

impl PeerManager {
    pub fn new(config: PeerManagerConfig) -> Self {
        Self {
            config,
            candidates: BTreeMap::new(),
            static_peers: BTreeSet::new(),
            taken_back: BTreeSet::new(),
            dialing: BTreeSet::new(),
            outbound: BTreeSet::new(),
            inbound: BTreeSet::new(),
            from_book: BTreeSet::new(),
            feeler: None,
            blocks_only: BTreeSet::new(),
            allows_extra_full_relay: false,
        }
    }

    pub fn num_outbound(&self) -> usize {
        self.outbound.len()
    }

    pub fn num_inbound(&self) -> usize {
        self.inbound.len()
    }

    /// Connections the node dialed that carry everything.
    pub fn num_full_relay_outbound(&self) -> usize {
        self.outbound.difference(&self.blocks_only).count()
    }

    /// Connections the node dialed for blocks alone.
    pub fn num_blocks_only_outbound(&self) -> usize {
        self.outbound.intersection(&self.blocks_only).count()
    }

    /// What the dial of `addr`, or the connection the node dialed to it, is for. For a
    /// metric and a log line: an address the manager neither dials nor is connected to, which
    /// no caller asks about, counts as a given peer's.
    pub fn dial_kind(&self, addr: SocketAddr) -> DialKind {
        if self.is_feeler(addr) {
            DialKind::Feeler
        } else if self.blocks_only.contains(&addr) {
            DialKind::BlocksOnly
        } else if self.from_book.contains(&addr) {
            DialKind::FullRelay
        } else {
            DialKind::Given
        }
    }

    pub fn num_candidates(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_connected(&self, addr: SocketAddr) -> bool {
        self.outbound.contains(&addr) || self.inbound.contains(&addr)
    }

    /// Whether a connection or a dial uses `addr`, the feeler's included: a disconnect names
    /// just the address, so each has one link or dial.
    fn is_in_use(&self, addr: SocketAddr) -> bool {
        self.is_connected(addr) || self.dialing.contains(&addr) || self.feeler == Some(addr)
    }

    /// Takes back [`Self::add_static_peer`]: the address is not dialed again. A dial under
    /// way runs to its end and a connection stays until it closes; neither makes the address
    /// a candidate again.
    pub fn remove_static_peer(&mut self, addr: SocketAddr) {
        if self.static_peers.remove(&addr) {
            self.candidates.remove(&addr);
            if self.dialing.contains(&addr) || self.outbound.contains(&addr) {
                self.taken_back.insert(addr);
            }
        }
    }

    /// Whether the operator named `addr` ([`Self::add_static_peer`]).
    pub fn is_static_peer(&self, addr: SocketAddr) -> bool {
        self.static_peers.contains(&addr)
    }

    /// Makes `addr` a candidate to dial now, unless it is one already, is connected or is
    /// being dialed.
    pub fn add_candidate(&mut self, addr: SocketAddr) {
        if self.is_in_use(addr) || self.candidates.contains_key(&addr) {
            return;
        }
        self.candidates.insert(
            addr,
            Candidate {
                failures: 0,
                retry_at: 0,
            },
        );
    }

    /// Names a static peer: dialed now, unless it is connected or being dialed, even if it was
    /// waiting out a backoff as a discovered address. The address of the feeler is dialed
    /// when the feeler ends. One the node dialed for blocks alone stays so for that
    /// connection, and is dialed as a static peer, to carry everything, when it closes. One whose IP is banned is kept and
    /// dialed when the ban ends: [`Self::next_dials`] passes over it until then.
    pub fn add_static_peer(&mut self, addr: SocketAddr) {
        self.static_peers.insert(addr);
        self.taken_back.remove(&addr);
        self.candidates.remove(&addr);
        self.add_candidate(addr);
    }

    /// Addresses to dial now to fill the outbound slots that carry everything, which are the
    /// only ones a candidate takes; each is marked dialing until
    /// [`Self::dial_succeeded`] or [`Self::dial_failed`].
    /// Each address comes with the failures recorded against it so far, which a failed dial
    /// passes back to [`Self::dial_failed`] to continue the backoff ladder.
    /// A candidate is eligible if its retry time is at or before `now` (seconds since the
    /// Unix epoch) and `is_banned` returns false for its IP. Other candidates stay queued.
    pub fn next_dials(
        &mut self,
        is_banned: impl Fn(IpAddr) -> bool,
        now: u64,
    ) -> Vec<(SocketAddr, u32)> {
        let mut dials = Vec::new();
        let free = self.num_free_full_relay_slots();
        for (addr, candidate) in &self.candidates {
            if dials.len() >= free {
                break;
            }
            if candidate.retry_at <= now && !is_banned(addr.ip()) {
                dials.push((*addr, candidate.failures));
            }
        }
        for (addr, _) in &dials {
            self.candidates.remove(addr);
            self.dialing.insert(*addr);
        }
        dials
    }

    /// Whether an outbound slot of `kind` is free for an address the caller's address book
    /// chooses. One that carries everything is free if no connection and no dial holds it
    /// and no candidate waits for it: a candidate that waits to be dialed again, such as a
    /// static peer that was down, keeps its slot, so the book's addresses never take the
    /// place of the peers the node was given. While the extra slot is allowed
    /// ([`Self::allow_extra_full_relay`]) there is one more of these. One for blocks alone
    /// is free while there are fewer connections and dials for blocks alone than such
    /// slots: no candidate takes one.
    pub fn has_free_outbound_slot(&self, kind: OutboundSlot) -> bool {
        match kind {
            OutboundSlot::FullRelay => self.num_free_full_relay_slots() > self.candidates.len(),
            OutboundSlot::BlocksOnly => self.blocks_only.len() < self.config.max_blocks_only,
        }
    }

    /// The kind of outbound slot that is free for an address the caller's address book
    /// chooses ([`Self::has_free_outbound_slot`]): one that carries everything if one is
    /// free, and else one for blocks alone. `None` if neither is free.
    pub fn free_book_slot(&self) -> Option<OutboundSlot> {
        [OutboundSlot::FullRelay, OutboundSlot::BlocksOnly]
            .into_iter()
            .find(|slot| self.has_free_outbound_slot(*slot))
    }

    /// The outbound slots that carry everything and that no connection and no dial holds:
    /// one more than `max_outbound` of them while the extra one is allowed
    /// ([`Self::allow_extra_full_relay`]).
    fn num_free_full_relay_slots(&self) -> usize {
        // A local count of slots, far below the largest `usize`. More connections than
        // slots, which a node has once the extra slot is taken back, leave none free.
        self.config
            .max_outbound
            .saturating_add(usize::from(self.allows_extra_full_relay))
            .saturating_sub(self.num_full_relay())
    }

    /// Allows, or takes back, one outbound slot that carries everything beyond
    /// `max_outbound`, which a node opens while its chain's tip is stale (design §1.1). It is
    /// filled as the others are, so a candidate that waits takes it before an address of the
    /// caller's address book does. Taking it back closes no connection: the caller chooses
    /// the one to close.
    pub const fn allow_extra_full_relay(&mut self, is_allowed: bool) {
        self.allows_extra_full_relay = is_allowed;
    }

    /// Whether the extra outbound slot is allowed ([`Self::allow_extra_full_relay`]).
    pub const fn allows_extra_full_relay(&self) -> bool {
        self.allows_extra_full_relay
    }

    /// Whether `addr` is being dialed or connected as an address the caller's address book
    /// chose ([`Self::start_book_dial`]).
    pub fn is_from_book(&self, addr: SocketAddr) -> bool {
        self.from_book.contains(&addr)
    }

    /// Whether `addr` is being dialed or connected for blocks alone.
    pub fn is_blocks_only(&self, addr: SocketAddr) -> bool {
        self.blocks_only.contains(&addr)
    }

    /// The addresses that hold an outbound slot: those connected to and those being dialed.
    pub fn outbound_and_dialing(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.outbound.iter().chain(&self.dialing).copied()
    }

    /// Every address the node has a connection with that holds a slot, in either direction
    /// and from the moment a connection is accepted: none it is still dialing.
    pub fn connected(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.outbound.iter().chain(&self.inbound).copied()
    }

    /// Every address the node is connected with, in either direction and from the moment a
    /// connection is accepted, or is dialing, the feeler's included.
    pub fn connected_and_dialing(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.outbound_and_dialing()
            .chain(self.inbound.iter().copied())
            .chain(self.feeler)
    }

    /// Takes an outbound slot of `kind` for `addr`, an address the caller's address book
    /// chose, and returns whether the caller is to dial it now: the address is marked dialing
    /// until [`Self::dial_succeeded`] or [`Self::dial_failed`]. Refused, with nothing changed,
    /// if no slot of the kind is free, or if the address is connected, being dialed, or a
    /// candidate, which is dialed on its own schedule. The caller dials no banned address.
    pub fn start_book_dial(&mut self, addr: SocketAddr, kind: OutboundSlot) -> bool {
        if !self.has_free_outbound_slot(kind)
            || self.is_in_use(addr)
            || self.candidates.contains_key(&addr)
        {
            return false;
        }
        self.dialing.insert(addr);
        self.from_book.insert(addr);
        if kind == OutboundSlot::BlocksOnly {
            self.blocks_only.insert(addr);
        }
        true
    }

    /// Whether a feeler connection is being dialed or open.
    pub fn has_feeler(&self) -> bool {
        self.feeler.is_some()
    }

    /// Whether `addr` is the address of the feeler connection.
    pub fn is_feeler(&self, addr: SocketAddr) -> bool {
        self.feeler == Some(addr)
    }

    /// Makes `addr` the address of the node's one feeler connection, and returns whether the
    /// caller is to dial it now: it is the feeler's until [`Self::dial_failed`] or
    /// [`Self::disconnected`], and holds no outbound slot. Refused, with nothing changed, if
    /// there is a feeler already, or if the address is connected, being dialed, or a
    /// candidate. The caller dials no banned address.
    pub fn start_feeler(&mut self, addr: SocketAddr) -> bool {
        if self.has_feeler() || self.is_in_use(addr) || self.candidates.contains_key(&addr) {
            return false;
        }
        self.feeler = Some(addr);
        true
    }

    /// A dial completed: the address holds an outbound slot, unless it is the feeler's.
    pub fn dial_succeeded(&mut self, addr: SocketAddr) {
        if self.is_feeler(addr) {
            return;
        }
        self.dialing.remove(&addr);
        self.outbound.insert(addr);
    }

    /// A dial failed: back off, or forget the address after too many failures. `failures`
    /// counts this one. A static peer is dialed again after the static interval, whatever the
    /// count. An address the address book chose is forgotten at its first failure, unless it
    /// has become a static peer, and so is the feeler's.
    pub fn dial_failed(&mut self, addr: SocketAddr, now: u64, failures: u32) {
        if self.is_feeler(addr) {
            self.end_feeler(addr);
            return;
        }
        self.dialing.remove(&addr);
        self.blocks_only.remove(&addr);
        let was_from_book = self.from_book.remove(&addr);
        if self.taken_back.remove(&addr) {
            return;
        }
        let wait = if self.static_peers.contains(&addr) {
            self.config.static_retry_secs
        } else if was_from_book || failures >= self.config.max_dial_failures {
            return;
        } else {
            self.config.backoff.for_failures(failures)
        };
        let retry_at = now.saturating_add(wait);
        self.candidates
            .insert(addr, Candidate { failures, retry_at });
    }

    /// Accept an inbound connection if the inbound limits leave room and no connection or
    /// dial already uses the same IP and port.
    /// The connection counts until [`Self::disconnected`], even during the preamble and
    /// the key exchange.
    pub fn accept_inbound(&mut self, addr: SocketAddr) -> bool {
        if self.is_in_use(addr)
            || self.inbound.len() >= self.config.max_inbound
            || !self.is_under_inbound_cap_of_ip(addr)
        {
            return false;
        }
        self.candidates.remove(&addr);
        self.inbound.insert(addr);
        true
    }

    /// Whether [`Self::accept_inbound`] refuses `addr` for the cap on inbound connections
    /// alone, so that closing one of them makes room for it.
    pub fn is_refused_by_inbound_cap_alone(&self, addr: SocketAddr) -> bool {
        !self.is_in_use(addr)
            && self.inbound.len() >= self.config.max_inbound
            && self.is_under_inbound_cap_of_ip(addr)
    }

    /// Whether one more inbound connection from the IP of `addr` is within the cap for one
    /// IP, which a loopback address is exempt from.
    fn is_under_inbound_cap_of_ip(&self, addr: SocketAddr) -> bool {
        addr.ip().is_loopback()
            || self
                .inbound
                .iter()
                .filter(|other| other.ip() == addr.ip())
                .count()
                < self.config.max_inbound_per_ip
    }

    /// Retry configured addresses in either direction and discovered outbound peers only,
    /// without those the address book chose. The feeler's address is retried only as a static peer.
    pub fn disconnected(&mut self, addr: SocketAddr, now: u64) {
        if self.is_feeler(addr) {
            self.end_feeler(addr);
            return;
        }
        let was_outbound = self.outbound.remove(&addr);
        if !was_outbound && !self.inbound.remove(&addr) {
            return;
        }
        if was_outbound {
            self.blocks_only.remove(&addr);
        }
        let was_from_book = was_outbound && self.from_book.remove(&addr);
        let wait = if self.static_peers.contains(&addr) {
            self.config.static_retry_secs
        } else if was_outbound && !self.taken_back.remove(&addr) && !was_from_book {
            self.config.reconnect_backoff_secs
        } else {
            return;
        };
        self.candidates.insert(
            addr,
            Candidate {
                failures: 0,
                retry_at: now.saturating_add(wait),
            },
        );
    }

    /// How many connections and dials hold an outbound slot that carries everything.
    fn num_full_relay(&self) -> usize {
        // A local count of sets of connections, far below the largest `usize`.
        self.outbound
            .len()
            .saturating_add(self.dialing.len())
            .checked_sub(self.blocks_only.len())
            .expect("every address for blocks alone is being dialed or connected")
    }

    /// Ends the feeler connection to `addr`. A static peer named meanwhile is dialed now.
    fn end_feeler(&mut self, addr: SocketAddr) {
        self.feeler = None;
        if self.static_peers.contains(&addr) {
            self.add_candidate(addr);
        }
    }
}

#[cfg(test)]
#[path = "peer_manager_test.rs"]
mod peer_manager_test;
