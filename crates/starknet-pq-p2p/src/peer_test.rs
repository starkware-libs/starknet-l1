use std::net::Ipv4Addr;

use super::*;
use crate::block::test_support::header;
use crate::storage::{Arrival, BlockStatus};
use crate::units::Height;

/// A peer whose `Handshake` is due by second 100.
fn peer(direction: Direction) -> Peer {
    Peer::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        direction,
        0,
        ConnectionNonce(1),
        100,
        4,
    )
}

#[test]
fn peer_starts_unhandshaken_and_idle() {
    let peer = peer(Direction::Inbound);
    assert!(!peer.is_handshaken());
    assert!(!peer.is_syncing());
    assert_eq!(peer.claimed_work, Work::ZERO);
}

#[test]
fn the_handshake_is_overdue_from_its_deadline_and_only_until_it_arrives() {
    let mut peer = peer(Direction::Inbound);
    assert!(!peer.is_handshake_overdue(99));
    assert!(peer.is_handshake_overdue(100));
    assert!(peer.is_handshake_overdue(101));
    peer.relay_txs = Some(false);
    assert!(!peer.is_handshake_overdue(101));
}

#[test]
fn a_sync_reply_is_overdue_from_its_deadline_and_only_while_awaited() {
    let mut peer = peer(Direction::Outbound);
    // Nothing is awaited: no deadline counts, whatever the fields hold.
    peer.headers_deadline = 10;
    peer.tx_hashes_deadline = 10;
    assert!(!peer.is_sync_reply_overdue(u64::MAX));

    peer.headers_in_flight = true;
    assert!(!peer.is_sync_reply_overdue(9));
    assert!(peer.is_sync_reply_overdue(10));
    assert!(peer.is_sync_reply_overdue(11));
    peer.headers_in_flight = false;
    assert!(!peer.is_sync_reply_overdue(11));

    peer.tx_hashes_in_flight.push_back(StoredHeader {
        header: header(BlockHash::default(), 0),
        height: Height(1),
        total_work: Work::from(2),
        status: BlockStatus::Stored,
        arrival: Arrival::GENESIS,
        validated_secs: Some(0),
    });
    peer.tx_hashes_deadline = 20;
    assert!(!peer.is_sync_reply_overdue(19));
    assert!(peer.is_sync_reply_overdue(20));
    // Either reply being late is enough.
    peer.headers_in_flight = true;
    peer.headers_deadline = 30;
    assert!(peer.is_sync_reply_overdue(20));
    peer.tx_hashes_in_flight.clear();
    assert!(!peer.is_sync_reply_overdue(29));
    assert!(peer.is_sync_reply_overdue(30));
}

#[test]
fn syncing_covers_every_phase() {
    let mut peer = peer(Direction::Outbound);
    peer.headers_in_flight = true;
    assert!(peer.is_syncing());
    peer.headers_in_flight = false;
    peer.sync_queue.push_back(BlockHash::default());
    assert!(peer.is_syncing());
    peer.sync_queue.clear();
    peer.sync_in_flight.insert(BlockHash::default());
    assert!(peer.is_syncing());
    peer.sync_in_flight.clear();
    peer.headers_paused = true;
    assert!(peer.is_syncing());
    peer.headers_paused = false;
    peer.header_queue.push_back(StoredHeader {
        header: header(BlockHash::default(), 0),
        height: Height(1),
        total_work: Work::from(2),
        status: BlockStatus::Stored,
        arrival: Arrival::GENESIS,
        validated_secs: Some(0),
    });
    assert!(peer.is_syncing());
    let queued = peer.header_queue.pop_front().unwrap();
    peer.tx_hashes_in_flight.push_back(queued);
    assert!(peer.is_syncing());
    peer.tx_hashes_in_flight.clear();
    assert!(!peer.is_syncing());
    assert!(!peer.is_pool_peer());
    peer.relay_txs = Some(false);
    assert!(peer.is_handshaken() && !peer.is_pool_peer());
    peer.relay_txs = Some(true);
    assert!(peer.is_pool_peer());
}

#[test]
fn fallbacks_exclude_the_asked_peer_and_duplicates() {
    let mut request = InFlightRequest::new(PeerId(1), 100, None);
    request.add_fallback(PeerId(1));
    request.add_fallback(PeerId(2));
    request.add_fallback(PeerId(2));
    request.add_fallback(PeerId(3));
    assert_eq!(request.fallbacks, VecDeque::from([PeerId(2), PeerId(3)]));
    request.forget(PeerId(2));
    assert_eq!(request.fallbacks, VecDeque::from([PeerId(3)]));
}

fn tx_hash(byte: u8) -> TxHash {
    TxHash(Digest([byte; 32]))
}

#[test]
fn the_requests_in_flight_are_counted_by_the_peer_each_is_with() {
    let (first, second) = (PeerId(1), PeerId(2));
    let mut requests = InFlightRequests::default();
    requests.insert(tx_hash(1), InFlightRequest::new(first, 100, None));
    requests.insert(tx_hash(2), InFlightRequest::new(first, 100, None));
    requests.insert(tx_hash(3), InFlightRequest::new(second, 100, None));
    assert_eq!(requests.num_asked_of(first), 2);
    assert_eq!(requests.num_asked_of(second), 1);
    assert_eq!(requests.num_asked_of(PeerId(3)), 0);

    // A request put in place of another counts for its peer, and no more for the other's.
    requests.insert(tx_hash(1), InFlightRequest::new(second, 100, None));
    assert_eq!(requests.num_asked_of(first), 1);
    assert_eq!(requests.num_asked_of(second), 2);

    requests.ask_instead(&tx_hash(2), second);
    assert_eq!(requests.get(&tx_hash(2)).unwrap().asked(), second);
    assert_eq!(requests.num_asked_of(first), 0);
    assert_eq!(requests.num_asked_of(second), 3);
    // Asking a peer for a transaction no request is in flight for changes nothing.
    requests.ask_instead(&tx_hash(9), first);
    assert_eq!(requests.num_asked_of(first), 0);

    assert_eq!(
        requests.remove(&tx_hash(3)),
        Some(InFlightRequest::new(second, 100, None))
    );
    assert_eq!(requests.remove(&tx_hash(3)), None);
    assert_eq!(requests.num_asked_of(second), 2);
    assert!(requests.contains_key(&tx_hash(1)));
    assert!(!requests.contains_key(&tx_hash(3)));
}

#[test]
fn a_waiting_transaction_is_queued_once_and_taken_in_the_order_announced() {
    let mut waiting = WaitingTxAnnounces::default();
    assert!(waiting.is_empty());
    for byte in [1, 2, 1, 3] {
        waiting.push(tx_hash(byte));
    }
    assert_eq!(waiting.len(), 3);
    assert!(waiting.contains(&tx_hash(1)));
    assert_eq!(waiting.take_first(2), vec![tx_hash(1), tx_hash(2)]);
    // One taken out waits no longer, and can be queued again, behind the others.
    assert!(!waiting.contains(&tx_hash(1)));
    waiting.push(tx_hash(1));
    // More than there are takes them all.
    assert_eq!(waiting.take_first(5), vec![tx_hash(3), tx_hash(1)]);
    assert!(waiting.is_empty());
    assert_eq!(waiting.take_first(1), vec![]);
}

#[test]
fn a_waiting_transaction_taken_out_leaves_the_others_in_their_order() {
    let mut waiting = WaitingTxAnnounces::default();
    for byte in [1, 2, 3] {
        waiting.push(tx_hash(byte));
    }
    waiting.remove(&tx_hash(2));
    // One that does not wait changes nothing.
    waiting.remove(&tx_hash(9));
    assert!(!waiting.contains(&tx_hash(2)));
    assert_eq!(waiting.len(), 2);
    // It can wait again, behind the others.
    waiting.push(tx_hash(2));
    assert_eq!(
        waiting.take_first(3),
        vec![tx_hash(1), tx_hash(3), tx_hash(2)]
    );
}
