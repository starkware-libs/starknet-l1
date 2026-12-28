use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::inbound_eviction::{EvictionCandidate, select_to_evict};

/// The address of the candidate numbered `number`.
fn addr(number: u16) -> SocketAddr {
    SocketAddr::from(([8, 8, 8, 8], number))
}

/// The time the candidate numbered `number` connected: a higher number is younger.
fn connected_at(start: Instant, number: u16) -> Instant {
    start + Duration::from_secs(u64::from(number))
}

/// The 28 candidates numbered 0 to 27, each in a network group of its own whose place is its
/// number, that connected in the order of their numbers, want transactions and brought
/// nothing.
///
/// Of these, the steps protect: 24 to 27 for their groups; 16 to 23, the last of the rest,
/// which all answered no `Ping`; 0 to 3 and then 4 to 7, the oldest, as none sent a
/// transaction or a block; and 8 to 11, the oldest half of the rest. Left are 12 to 15,
/// each alone in its group, and 15 is the youngest.
fn candidates(start: Instant) -> Vec<EvictionCandidate> {
    (0..28)
        .map(|number| EvictionCandidate {
            addr: addr(number),
            group_place: u64::from(number),
            connected_at: connected_at(start, number),
            min_ping: None,
            last_novel_tx: None,
            last_novel_block: None,
            relay_txs: Some(true),
        })
        .collect()
}

#[test]
fn youngest_connection_is_closed_when_no_group_has_more_than_another() {
    assert_eq!(select_to_evict(candidates(Instant::now())), Some(addr(15)));
}

#[test]
fn youngest_connection_of_the_group_with_the_most_is_closed() {
    let mut candidates = candidates(Instant::now());
    candidates[13].group_place = 12;

    assert_eq!(select_to_evict(candidates), Some(addr(13)));
}

/// The 20 connections are the 4 protected for their groups, the 8 for their pings, the 4 for
/// their transactions and the 4 for their blocks. Of 21, the one left is 8: 17 to 20 and 9
/// to 16 are protected first, then 0 to 3 and 4 to 7.
#[test]
fn no_connection_is_closed_when_every_one_is_protected() {
    let mut candidates = candidates(Instant::now());
    candidates.truncate(21);
    assert_eq!(select_to_evict(candidates.clone()), Some(addr(8)));

    candidates.truncate(20);
    assert_eq!(select_to_evict(candidates), None);
    assert_eq!(select_to_evict(Vec::new()), None);
}

/// Candidate 15 takes the place of 24 among the four protected, and 24 that of 16 among the next
/// eight, so 16 is the youngest left.
#[test]
fn connection_of_a_group_placed_among_the_four_highest_is_not_closed() {
    let mut candidates = candidates(Instant::now());
    candidates[15].group_place = 100;

    assert_eq!(select_to_evict(candidates), Some(addr(16)));
}

/// Candidate 15 takes the place of 16 among the eight protected, so 16 is the youngest left.
#[test]
fn connection_that_answered_a_ping_is_not_closed_before_one_that_answered_none() {
    let mut candidates = candidates(Instant::now());
    candidates[15].min_ping = Some(Duration::from_secs(60));

    assert_eq!(select_to_evict(candidates), Some(addr(16)));
}

/// All answered a `Ping`, 0 to 7 the fastest, so 16 to 23 are not protected for theirs
/// and 23 is the youngest left: 8 to 11 are protected as the oldest without a transaction,
/// 12 to 15 without a block, and 16 to 19 as the oldest half of the rest.
#[test]
fn connections_with_the_shortest_pings_are_protected() {
    let mut candidates = candidates(Instant::now());
    for (number, candidate) in (0..).zip(&mut candidates) {
        candidate.min_ping = Some(Duration::from_millis(100 + number));
    }

    assert_eq!(select_to_evict(candidates), Some(addr(23)));
}

/// Candidate 15 takes the place of 3 among the four protected, which moves each later protection
/// one connection on, so 11 to 14 are left.
#[test]
fn connection_that_last_sent_a_new_transaction_is_not_closed() {
    let start = Instant::now();
    let mut candidates = candidates(start);
    candidates[15].last_novel_tx = Some(start);

    assert_eq!(select_to_evict(candidates), Some(addr(14)));
}

/// Candidate 15 takes the place of 7 among the four protected, so 7 to 10 are the oldest
/// half of the rest and 11 to 14 are left.
#[test]
fn connection_that_last_sent_a_new_block_is_not_closed() {
    let start = Instant::now();
    let mut candidates = candidates(start);
    candidates[15].last_novel_block = Some(start);

    assert_eq!(select_to_evict(candidates), Some(addr(14)));
}

/// Candidates 11 to 14 sent a block after 15 did, so they are the four protected for
/// their blocks. Candidate 15 wants no transactions and has a protection of its own: 4 to
/// 6 are then the oldest half of the rest and 7 to 10 are left. Were 15 a peer that wants
/// transactions, 4 to 7 would be the oldest half and 15 the youngest left.
#[test]
fn connection_for_blocks_alone_that_sent_a_new_block_has_a_protection_of_its_own() {
    let start = Instant::now();
    let mut candidates = candidates(start);
    candidates[15].last_novel_block = Some(start);
    for candidate in &mut candidates[11..15] {
        candidate.last_novel_block = Some(start + Duration::from_secs(1));
    }
    assert_eq!(select_to_evict(candidates.clone()), Some(addr(15)));

    candidates[15].relay_txs = Some(false);
    assert_eq!(select_to_evict(candidates), Some(addr(10)));
}

/// A connection whose handshake has not come wants nothing yet, so one that wants
/// transactions is protected before it, however young: with no handshake taken the youngest
/// left is 15, and once 15 alone has said it wants transactions it is protected first, each
/// later protection moves one connection back, and 14 is the youngest left.
#[test]
fn connection_without_a_handshake_is_closed_before_a_younger_one_that_wants_transactions() {
    let mut candidates = candidates(Instant::now());
    for candidate in &mut candidates {
        candidate.relay_txs = None;
    }
    assert_eq!(select_to_evict(candidates.clone()), Some(addr(15)));

    candidates[15].relay_txs = Some(true);
    assert_eq!(select_to_evict(candidates), Some(addr(14)));
}
