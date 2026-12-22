//! The connection manager (design §1.2): which discovered nodes to dial, slot refill, backoff
//! after failed dials and disconnects, caps on inbound connections, and bans. The design is reth's
//! `PeersManager`, reduced to what Starknet L1 needs; without I/O, the service drives it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};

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
    /// Outbound connections to keep: the design's "~8".
    pub max_outbound: usize,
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
            max_inbound: 32,
            max_inbound_per_ip: 10,
            backoff: BackoffDurations::default(),
            reconnect_backoff_secs: 60,
            max_dial_failures: 8,
            static_retry_secs: 5,
        }
    }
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
    /// IP → the first second since the Unix epoch at which it is no longer banned.
    bans: HashMap<IpAddr, u64>,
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
            bans: HashMap::new(),
        }
    }

    pub fn num_outbound(&self) -> usize {
        self.outbound.len()
    }

    pub fn num_inbound(&self) -> usize {
        self.inbound.len()
    }

    pub fn num_candidates(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_connected(&self, addr: SocketAddr) -> bool {
        self.outbound.contains(&addr) || self.inbound.contains(&addr)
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

    /// Whether `ip` is banned at `now`.
    pub fn is_banned(&self, ip: IpAddr, now: u64) -> bool {
        self.bans.get(&ip).is_some_and(|until| *until > now)
    }

    /// Forgets the bans that ended by `now`, so that the table does not grow with the bans
    /// ever made.
    pub fn forget_ended_bans(&mut self, now: u64) {
        self.bans.retain(|_, until| *until > now);
    }

    /// The number of bans held, ended or not.
    pub fn num_bans(&self) -> usize {
        self.bans.len()
    }

    /// Offers a discovered address. Known, connected, dialing or banned addresses are ignored.
    pub fn add_candidate(&mut self, addr: SocketAddr, now: u64) {
        if !self.is_banned(addr.ip(), now) {
            self.insert_candidate(addr);
        }
    }

    /// Makes `addr` a candidate to dial now, unless it is one already, is connected or is
    /// being dialed.
    fn insert_candidate(&mut self, addr: SocketAddr) {
        if self.is_connected(addr)
            || self.dialing.contains(&addr)
            || self.candidates.contains_key(&addr)
        {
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
    /// waiting out a backoff as a discovered address. One whose IP is banned is kept and
    /// dialed when the ban ends: [`Self::next_dials`] passes over it until then.
    pub fn add_static_peer(&mut self, addr: SocketAddr) {
        self.static_peers.insert(addr);
        self.taken_back.remove(&addr);
        self.candidates.remove(&addr);
        self.insert_candidate(addr);
    }

    /// Addresses to dial now to fill the outbound slots; each is marked dialing until
    /// [`Self::dial_succeeded`] or [`Self::dial_failed`].
    /// Each address comes with the failures recorded against it so far, which a failed dial
    /// passes back to [`Self::dial_failed`] to continue the backoff ladder.
    pub fn next_dials(&mut self, now: u64) -> Vec<(SocketAddr, u32)> {
        let mut dials = Vec::new();
        let free = self
            .config
            .max_outbound
            .saturating_sub(self.outbound.len() + self.dialing.len());
        for (addr, candidate) in &self.candidates {
            if dials.len() >= free {
                break;
            }
            if candidate.retry_at <= now && !self.is_banned(addr.ip(), now) {
                dials.push((*addr, candidate.failures));
            }
        }
        for (addr, _) in &dials {
            self.candidates.remove(addr);
            self.dialing.insert(*addr);
        }
        dials
    }

    /// A dial completed: the address holds an outbound slot.
    pub fn dial_succeeded(&mut self, addr: SocketAddr) {
        self.dialing.remove(&addr);
        self.outbound.insert(addr);
    }

    /// A dial failed: back off, or forget the address after too many failures. `failures`
    /// counts this one. A static peer is dialed again after the static interval, whatever the
    /// count.
    pub fn dial_failed(&mut self, addr: SocketAddr, now: u64, failures: u32) {
        self.dialing.remove(&addr);
        if self.taken_back.remove(&addr) {
            return;
        }
        let wait = if self.static_peers.contains(&addr) {
            self.config.static_retry_secs
        } else if failures >= self.config.max_dial_failures {
            return;
        } else {
            self.config.backoff.for_failures(failures)
        };
        let retry_at = now.saturating_add(wait);
        self.candidates
            .insert(addr, Candidate { failures, retry_at });
    }

    /// Accept an inbound connection if its source IP is allowed, the inbound limits
    /// leave room and no connection or dial already uses the same IP and port.
    /// The connection counts until [`Self::disconnected`], even during the preamble.
    pub fn accept_inbound(&mut self, addr: SocketAddr, now: u64) -> bool {
        // A disconnect identifies just the address. Keep one link or dial per endpoint.
        if self.is_connected(addr)
            || self.dialing.contains(&addr)
            || self.is_banned(addr.ip(), now)
            || self.inbound.len() >= self.config.max_inbound
        {
            return false;
        }
        if !addr.ip().is_loopback() {
            let from_ip = self.inbound.iter().filter(|other| other.ip() == addr.ip());
            if from_ip.count() >= self.config.max_inbound_per_ip {
                return false;
            }
        }
        self.candidates.remove(&addr);
        self.inbound.insert(addr);
        true
    }

    /// Retry configured addresses in either direction and discovered outbound peers only.
    pub fn disconnected(&mut self, addr: SocketAddr, now: u64) {
        let was_outbound = self.outbound.remove(&addr);
        if !was_outbound && !self.inbound.remove(&addr) {
            return;
        }
        let wait = if self.static_peers.contains(&addr) {
            self.config.static_retry_secs
        } else if was_outbound && !self.taken_back.remove(&addr) {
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

    /// Bans `ip` until `until`, in seconds since the Unix epoch and exclusive: the IP is
    /// banned at every time before `until` and may be dialed and accepted at `until` itself.
    /// Drops its discovered candidates. A static peer on that IP stays a candidate, so that it is dialed again
    /// when the ban ends: nothing else would offer it again.
    pub fn ban(&mut self, ip: IpAddr, until: u64) {
        self.bans.insert(ip, until);
        let static_peers = &self.static_peers;
        self.candidates
            .retain(|addr, _| addr.ip() != ip || static_peers.contains(addr));
    }
}

#[cfg(test)]
#[path = "peer_manager_test.rs"]
mod peer_manager_test;
