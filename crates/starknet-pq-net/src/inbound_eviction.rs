//! Which inbound connection a node closes to take a new one when its inbound slots are full
//! (design §1.4), after Bitcoin Core's `SelectNodeToEvict`. A node that refused every
//! connection past its cap could be shut off from honest peers by whoever fills the slots
//! first. So it protects the connections that are costly to imitate: those from network
//! groups a secret picks, those that answer fastest, those that last sent it a new
//! transaction or block, and the oldest. Of the rest it closes the youngest of the network
//! group that holds the most, which is where an attacker's connections gather.

use std::cmp::Ordering;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Connections protected for their network group: those whose groups the node's secret
/// places highest, whatever their groups.
const NUM_PROTECTED_BY_GROUP: usize = 4;
/// Connections protected for the shortest time a `Ping` took to be answered.
const NUM_PROTECTED_BY_PING: usize = 8;
/// Connections protected for having last sent a transaction the node took into its pool.
const NUM_PROTECTED_BY_TX: usize = 4;
/// Connections of peers that want no transactions protected for having last sent a block
/// the node connected.
const NUM_PROTECTED_BLOCKS_ONLY: usize = 8;
/// Connections protected for having last sent a block the node connected.
const NUM_PROTECTED_BY_BLOCK: usize = 4;

/// An inbound connection that may be closed for a new one, with what decides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EvictionCandidate {
    pub(crate) addr: SocketAddr,
    /// The place of the address's network group in the secret order of the groups
    /// (`AddressBook::group_place`): equal for two addresses of one group.
    pub(crate) group_place: u64,
    pub(crate) connected_at: Instant,
    /// The shortest time the peer took to answer a `Ping`, or `None` if it answered none.
    pub(crate) min_ping: Option<Duration>,
    /// When the peer last sent a transaction that the node took into its pool, if it did.
    pub(crate) last_novel_tx: Option<Instant>,
    /// When the peer last sent a block that the node connected, if it did.
    pub(crate) last_novel_block: Option<Instant>,
    /// Whether the peer wants transaction announcements, or `None` before its handshake.
    pub(crate) relay_txs: Option<bool>,
}

/// The address of the connection among `candidates` to close for a new inbound connection,
/// or `None` if every one is protected, in which case the new connection is refused.
/// Candidates that are equal in what a step compares keep the order they came in.
pub(crate) fn select_to_evict(mut candidates: Vec<EvictionCandidate>) -> Option<SocketAddr> {
    protect_last(
        &mut candidates,
        NUM_PROTECTED_BY_GROUP,
        |left, right| left.group_place.cmp(&right.group_place),
        |_| true,
    );
    // A peer that answered no `Ping` is protected last.
    protect_last(
        &mut candidates,
        NUM_PROTECTED_BY_PING,
        |left, right| match (left.min_ping, right.min_ping) {
            (Some(left), Some(right)) => right.cmp(&left),
            (left, right) => left.is_some().cmp(&right.is_some()),
        },
        |_| true,
    );
    protect_last(
        &mut candidates,
        NUM_PROTECTED_BY_TX,
        |left, right| {
            left.last_novel_tx
                .cmp(&right.last_novel_tx)
                .then((left.relay_txs == Some(true)).cmp(&(right.relay_txs == Some(true))))
                .then(right.connected_at.cmp(&left.connected_at))
        },
        |_| true,
    );
    // Peers that want no transactions seldom earn the protection above, which goes first to
    // peers that want them, so they have one of their own, as in Core, which protects the
    // block-relay-only connections of others.
    protect_last(
        &mut candidates,
        NUM_PROTECTED_BLOCKS_ONLY,
        |left, right| {
            (left.relay_txs == Some(false))
                .cmp(&(right.relay_txs == Some(false)))
                .then(left.last_novel_block.cmp(&right.last_novel_block))
                .then(right.connected_at.cmp(&left.connected_at))
        },
        |candidate| candidate.relay_txs == Some(false) && candidate.last_novel_block.is_some(),
    );
    protect_last(
        &mut candidates,
        NUM_PROTECTED_BY_BLOCK,
        |left, right| {
            left.last_novel_block
                .cmp(&right.last_novel_block)
                .then(right.connected_at.cmp(&left.connected_at))
        },
        |_| true,
    );
    // Half of the rest, the longest connected: an attacker cannot make its connections old.
    let num_protected_by_age = candidates.len() / 2;
    protect_last(
        &mut candidates,
        num_protected_by_age,
        |left, right| right.connected_at.cmp(&left.connected_at),
        |_| true,
    );

    // Of what is left, the group with the most connections, and of those with as many the
    // one whose youngest connection is the youngest. Its youngest connection is closed.
    candidates
        .iter()
        .max_by_key(|candidate| {
            let of_group = || {
                candidates
                    .iter()
                    .filter(|other| other.group_place == candidate.group_place)
            };
            let youngest_of_group = of_group().map(|other| other.connected_at).max();
            (
                of_group().count(),
                youngest_of_group,
                candidate.connected_at,
            )
        })
        .map(|candidate| candidate.addr)
}

/// Removes from `candidates` the last `num_protected` in the order of `compare` that
/// `is_eligible` holds for, and leaves the rest in that order. A candidate among the last
/// that is not eligible stays, and no other is protected in its place (Core's
/// `EraseLastKElements`).
fn protect_last(
    candidates: &mut Vec<EvictionCandidate>,
    num_protected: usize,
    compare: impl Fn(&EvictionCandidate, &EvictionCandidate) -> Ordering,
    is_eligible: impl Fn(&EvictionCandidate) -> bool,
) {
    candidates.sort_by(compare);
    // A local bound: with fewer candidates than protections all of them are the last.
    let first_protected = candidates.len().saturating_sub(num_protected);
    let last_candidates = candidates.split_off(first_protected);
    candidates.extend(
        last_candidates
            .into_iter()
            .filter(|candidate| !is_eligible(candidate)),
    );
}

#[cfg(test)]
#[path = "inbound_eviction_test.rs"]
mod inbound_eviction_test;
