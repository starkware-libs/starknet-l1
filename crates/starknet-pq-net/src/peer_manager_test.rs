use super::*;

fn not_banned(_ip: IpAddr) -> bool {
    false
}

fn dial_addrs(manager: &mut PeerManager, now: u64) -> Vec<SocketAddr> {
    manager
        .next_dials(not_banned, now)
        .into_iter()
        .map(|(addr, _)| addr)
        .collect()
}

#[test]
fn dial_failures_climb_the_backoff_ladder_until_the_candidate_is_forgotten() {
    let mut manager = PeerManager::new(PeerManagerConfig {
        max_dial_failures: 3,
        ..PeerManagerConfig::default()
    });
    manager.add_candidate(addr(1, 1));
    assert_eq!(manager.next_dials(not_banned, 0), vec![(addr(1, 1), 0)]);
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(manager.next_dials(not_banned, 29), vec![]);
    assert_eq!(manager.next_dials(not_banned, 30), vec![(addr(1, 1), 1)]);
    manager.dial_failed(addr(1, 1), 30, 2);
    assert_eq!(manager.next_dials(not_banned, 209), vec![]);
    assert_eq!(manager.next_dials(not_banned, 210), vec![(addr(1, 1), 2)]);
    manager.dial_failed(addr(1, 1), 210, 3);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(not_banned, 10_000), vec![]);
}

fn addr(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, last], port))
}

fn manager(max_outbound: usize, max_inbound: usize) -> PeerManager {
    PeerManager::new(PeerManagerConfig {
        max_outbound,
        max_blocks_only: 0,
        max_inbound,
        ..PeerManagerConfig::default()
    })
}

fn manager_with_blocks_only(max_outbound: usize, max_blocks_only: usize) -> PeerManager {
    PeerManager::new(PeerManagerConfig {
        max_outbound,
        max_blocks_only,
        ..PeerManagerConfig::default()
    })
}

#[test]
fn a_static_peer_is_dialed_again_at_a_short_interval_and_never_forgotten() {
    let mut manager = manager(8, 8);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(manager.next_dials(not_banned, 0), vec![(addr(1, 1), 0)]);
    // Far more failures than forget a discovered address.
    for failures in 1..=20 {
        let now = u64::from(failures - 1) * 5;
        manager.dial_failed(addr(1, 1), now, failures);
        assert_eq!(manager.next_dials(not_banned, now + 4), vec![]);
        assert_eq!(
            manager.next_dials(not_banned, now + 5),
            vec![(addr(1, 1), failures)]
        );
    }
    manager.dial_succeeded(addr(1, 1));
    // After a disconnect too, where a discovered address waits 60 s.
    manager.disconnected(addr(1, 1), 1_000);
    assert_eq!(manager.next_dials(not_banned, 1_004), vec![]);
    assert_eq!(manager.next_dials(not_banned, 1_005), vec![(addr(1, 1), 0)]);
}

#[test]
fn a_configured_endpoint_retries_after_an_inbound_disconnect() {
    let mut manager = manager(2, 2);
    let peer = addr(1, 1);
    let ephemeral_addr = addr(1, 49_152);
    manager.add_static_peer(peer);

    // A different source port leaves the configured candidate queued.
    assert!(manager.accept_inbound(ephemeral_addr));
    assert_eq!(manager.num_candidates(), 1);
    manager.disconnected(ephemeral_addr, 0);

    // An exact match cancels the queued dial and excludes a second inbound connection.
    assert!(manager.accept_inbound(peer));
    assert_eq!(manager.num_candidates(), 0);
    assert!(!manager.accept_inbound(peer));
    manager.disconnected(peer, 1);

    // At the retry deadline, only the endpoint being dialed is busy.
    assert_eq!(manager.next_dials(not_banned, 5), vec![]);
    assert_eq!(manager.next_dials(not_banned, 6), vec![(peer, 0)]);
    assert!(!manager.accept_inbound(peer));
    assert!(manager.accept_inbound(ephemeral_addr));
    manager.disconnected(ephemeral_addr, 6);

    // The established outbound connection still excludes an exact match.
    manager.dial_succeeded(peer);
    assert!(!manager.accept_inbound(peer));
    assert!(manager.accept_inbound(ephemeral_addr));
    manager.disconnected(ephemeral_addr, 7);
    manager.disconnected(peer, 8);
    assert_eq!(manager.num_candidates(), 1);

    // An inbound connection cancels the queued retry. Removal prevents the next one.
    assert!(manager.accept_inbound(peer));
    assert_eq!(manager.num_candidates(), 0);
    manager.remove_static_peer(peer);
    manager.disconnected(peer, 10);
    assert_eq!(manager.num_candidates(), 0);
}

#[test]
fn a_removed_static_peer_is_not_dialed_again() {
    let mut manager = manager(8, 8);
    manager.add_static_peer(addr(1, 1));
    manager.add_static_peer(addr(2, 1));
    manager.remove_static_peer(addr(1, 1));
    assert!(!manager.is_static_peer(addr(1, 1)));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(2, 1)]);
    // Removed while it is being dialed: the failed dial, its first, is the last one.
    manager.remove_static_peer(addr(2, 1));
    manager.dial_failed(addr(2, 1), 0, 1);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(dial_addrs(&mut manager, 10_000), vec![]);
    // An address that was never named is left alone.
    manager.add_candidate(addr(3, 1));
    manager.remove_static_peer(addr(3, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(3, 1)]);
}

#[test]
fn a_static_peer_removed_while_connected_is_forgotten_when_the_connection_closes() {
    let mut manager = manager(8, 8);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    // Removed during the dial, which then succeeds: the connection stays.
    manager.remove_static_peer(addr(1, 1));
    manager.dial_succeeded(addr(1, 1));
    assert!(manager.is_connected(addr(1, 1)));
    manager.disconnected(addr(1, 1), 100);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(dial_addrs(&mut manager, 10_000), vec![]);

    // Removed while connected, the same.
    manager.add_static_peer(addr(2, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(2, 1)]);
    manager.dial_succeeded(addr(2, 1));
    manager.remove_static_peer(addr(2, 1));
    manager.disconnected(addr(2, 1), 100);
    assert_eq!(dial_addrs(&mut manager, 10_000), vec![]);

    // Named again before the connection closes: it is a static peer again and redialed.
    manager.add_static_peer(addr(3, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(3, 1)]);
    manager.dial_succeeded(addr(3, 1));
    manager.remove_static_peer(addr(3, 1));
    manager.add_static_peer(addr(3, 1));
    manager.disconnected(addr(3, 1), 100);
    assert_eq!(dial_addrs(&mut manager, 104), vec![]);
    assert_eq!(dial_addrs(&mut manager, 105), vec![addr(3, 1)]);
}

#[test]
fn naming_a_backed_off_address_as_static_dials_it_now() {
    let mut manager = manager(8, 8);
    manager.add_candidate(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(dial_addrs(&mut manager, 1), vec![]);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 1), vec![addr(1, 1)]);
    // Named again while it is being dialed, or connected: nothing more to dial.
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 1), vec![]);
    manager.dial_succeeded(addr(1, 1));
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 1), vec![]);
}

#[test]
fn backoff_ladder() {
    let backoff = BackoffDurations::default();
    assert_eq!(backoff.for_failures(0), 30);
    assert_eq!(backoff.for_failures(1), 30);
    assert_eq!(backoff.for_failures(2), 180);
    assert_eq!(backoff.for_failures(3), 900);
    assert_eq!(backoff.for_failures(4), 3_600);
    assert_eq!(backoff.for_failures(99), 3_600);
}

#[test]
fn dials_fill_free_outbound_slots_in_address_order() {
    let mut manager = manager(2, 8);
    for last in [3, 1, 2] {
        manager.add_candidate(addr(last, 1));
    }
    assert_eq!(manager.num_candidates(), 3);
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1), addr(2, 1)]);
    assert_eq!(dial_addrs(&mut manager, 0), vec![]);
    manager.dial_succeeded(addr(1, 1));
    manager.dial_failed(addr(2, 1), 0, 1);
    assert_eq!(manager.num_outbound(), 1);
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(3, 1)]);
    // The failed address waits out its backoff (30 s), then is dialed again.
    manager.dial_failed(addr(3, 1), 0, 1);
    assert_eq!(dial_addrs(&mut manager, 29), vec![]);
    assert_eq!(dial_addrs(&mut manager, 30), vec![addr(2, 1)]);
}

#[test]
fn too_many_failures_forget_the_candidate() {
    let mut manager = manager(8, 8);
    manager.add_candidate(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.dial_failed(addr(1, 1), 0, 8);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(not_banned, 10_000), vec![]);
}

#[test]
fn known_addresses_are_not_added_twice() {
    let mut manager = manager(8, 8);
    manager.add_candidate(addr(1, 1));
    manager.add_candidate(addr(1, 1));
    assert_eq!(manager.num_candidates(), 1);
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.add_candidate(addr(1, 1));
    assert_eq!(manager.num_candidates(), 0);
    manager.dial_succeeded(addr(1, 1));
    manager.add_candidate(addr(1, 1));
    assert_eq!(manager.num_candidates(), 0);
    assert!(manager.is_connected(addr(1, 1)));
}

#[test]
fn inbound_connections_of_one_ip_are_capped_unless_it_is_loopback() {
    let mut manager = PeerManager::new(PeerManagerConfig {
        max_inbound: 32,
        max_inbound_per_ip: 2,
        ..PeerManagerConfig::default()
    });
    assert!(manager.accept_inbound(addr(1, 1)));
    assert!(manager.accept_inbound(addr(1, 2)));
    assert!(!manager.accept_inbound(addr(1, 3)));
    // Another IP is not held to it, and a closed connection frees a place.
    assert!(manager.accept_inbound(addr(2, 1)));
    manager.disconnected(addr(1, 1), 0);
    assert!(manager.accept_inbound(addr(1, 3)));
    // The total cap still applies to the others, and loopback is exempt from the per-IP cap
    // only.
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    for port in 0..10 {
        assert!(manager.accept_inbound(loopback(port)));
    }
    assert_eq!(manager.num_inbound(), 3 + 10);
    let mut small = PeerManager::new(PeerManagerConfig {
        max_inbound: 2,
        ..PeerManagerConfig::default()
    });
    assert!(small.accept_inbound(loopback(1)));
    assert!(small.accept_inbound(loopback(2)));
    assert!(!small.accept_inbound(loopback(3)));
}

#[test]
fn by_default_ten_connections_of_one_ip_are_accepted_and_the_eleventh_is_refused() {
    let mut manager = PeerManager::new(PeerManagerConfig::default());
    for port in 1..=10 {
        assert!(manager.accept_inbound(addr(1, port)));
    }
    assert!(!manager.accept_inbound(addr(1, 11)));
    assert_eq!(manager.num_inbound(), 10);
}

/// Closing an inbound connection makes room for a new one only where the cap on all of
/// them is what refuses it: not for an address in use, nor past the cap of its IP.
#[test]
fn only_the_cap_on_all_inbound_connections_refuses_what_closing_one_makes_room_for() {
    let mut manager = PeerManager::new(PeerManagerConfig {
        max_inbound: 3,
        max_inbound_per_ip: 2,
        ..PeerManagerConfig::default()
    });
    assert!(manager.accept_inbound(addr(1, 1)));
    assert!(manager.accept_inbound(addr(1, 2)));
    // Below the cap nothing is refused, so there is nothing to close a connection for.
    assert!(!manager.is_refused_by_inbound_cap_alone(addr(2, 1)));
    assert!(manager.accept_inbound(addr(2, 1)));

    assert!(manager.is_refused_by_inbound_cap_alone(addr(3, 1)));
    assert!(!manager.is_refused_by_inbound_cap_alone(addr(2, 1)));
    assert!(!manager.is_refused_by_inbound_cap_alone(addr(1, 3)));
    assert!(!manager.accept_inbound(addr(3, 1)));

    manager.disconnected(addr(1, 1), 0);
    assert!(!manager.is_refused_by_inbound_cap_alone(addr(3, 1)));
    assert!(manager.accept_inbound(addr(3, 1)));
}

#[test]
fn an_inbound_connection_over_the_cap_is_refused() {
    let mut manager = manager(8, 1);
    assert!(manager.accept_inbound(addr(1, 1)));
    assert!(!manager.accept_inbound(addr(2, 1)));
    assert_eq!(manager.num_inbound(), 1);
    manager.disconnected(addr(1, 1), 0);
    assert_eq!(manager.num_inbound(), 0);
    assert_eq!(manager.num_candidates(), 0);
    assert!(manager.accept_inbound(addr(2, 1)));
}

#[test]
fn the_candidates_of_a_banned_ip_are_kept_and_dialed_once_it_is_not_banned() {
    let mut manager = manager(8, 8);
    manager.add_static_peer(addr(1, 1));
    manager.add_candidate(addr(1, 2));
    manager.add_candidate(addr(2, 1));
    let is_banned = |ip| ip == addr(1, 1).ip();
    assert_eq!(manager.next_dials(is_banned, 0), vec![(addr(2, 1), 0)]);
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1), addr(1, 2)]);
}

#[test]
fn disconnected_outbound_peer_is_redialed_after_the_reconnect_backoff() {
    let mut manager = manager(8, 8);
    manager.add_candidate(addr(1, 1));
    dial_addrs(&mut manager, 0);
    manager.dial_succeeded(addr(1, 1));
    manager.disconnected(addr(1, 1), 1_000);
    assert_eq!(manager.num_outbound(), 0);
    assert_eq!(dial_addrs(&mut manager, 1_059), vec![]);
    assert_eq!(dial_addrs(&mut manager, 1_060), vec![addr(1, 1)]);
}

#[test]
fn book_dial_takes_a_free_outbound_slot_and_the_last_one_refuses_the_next() {
    let mut manager = manager(2, 0);
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(!manager.start_book_dial(addr(3, 1), OutboundSlot::FullRelay));
    assert_eq!(
        manager.outbound_and_dialing().collect::<Vec<_>>(),
        vec![addr(1, 1), addr(2, 1)]
    );

    // A connection holds the slot its dial took.
    manager.dial_succeeded(addr(1, 1));
    assert_eq!(manager.num_outbound(), 1);
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert_eq!(
        manager.outbound_and_dialing().collect::<Vec<_>>(),
        vec![addr(1, 1), addr(2, 1)]
    );
}

#[test]
fn book_dial_is_refused_for_an_address_that_is_dialed_connected_or_a_candidate() {
    let mut manager = manager(8, 8);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(!manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));

    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));
    manager.dial_succeeded(addr(2, 1));
    assert!(!manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));

    assert!(manager.accept_inbound(addr(3, 1)));
    assert!(!manager.start_book_dial(addr(3, 1), OutboundSlot::FullRelay));

    manager.add_static_peer(addr(4, 1));
    assert!(!manager.start_book_dial(addr(4, 1), OutboundSlot::FullRelay));
}

#[test]
fn failed_book_dial_frees_its_slot_and_makes_no_candidate() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(not_banned, 10_000), vec![]);
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    // The book may choose the address again.
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
}

#[test]
fn closed_connection_to_a_book_address_makes_no_candidate() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    manager.dial_succeeded(addr(1, 1));
    manager.disconnected(addr(1, 1), 0);
    assert_eq!(manager.num_outbound(), 0);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(not_banned, 10_000), vec![]);
}

/// The control: a discovered address that was not the book's is dialed again after the
/// reconnect backoff, and an address the book chose once is treated as any other when it is
/// later offered as a candidate.
#[test]
fn address_the_book_chose_once_is_a_candidate_like_any_other_afterwards() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    manager.dial_failed(addr(1, 1), 0, 1);

    manager.add_candidate(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.dial_succeeded(addr(1, 1));
    manager.disconnected(addr(1, 1), 100);
    assert_eq!(dial_addrs(&mut manager, 159), vec![]);
    assert_eq!(dial_addrs(&mut manager, 160), vec![addr(1, 1)]);
}

#[test]
fn book_address_named_static_while_dialed_is_dialed_again_when_the_dial_fails() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    manager.add_static_peer(addr(1, 1));
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(dial_addrs(&mut manager, 4), vec![]);
    assert_eq!(dial_addrs(&mut manager, 5), vec![addr(1, 1)]);
}

#[test]
fn feeler_holds_no_outbound_slot_and_is_the_only_one_until_it_ends() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));

    assert!(manager.start_feeler(addr(2, 1)));
    assert!(manager.is_feeler(addr(2, 1)));
    assert!(!manager.start_feeler(addr(3, 1)));
    manager.dial_succeeded(addr(2, 1));
    assert_eq!(manager.num_outbound(), 0);
    assert_eq!(
        manager.outbound_and_dialing().collect::<Vec<_>>(),
        [addr(1, 1)]
    );
    assert!(!manager.start_feeler(addr(3, 1)));

    manager.disconnected(addr(2, 1), 0);
    assert!(!manager.has_feeler());
    assert_eq!(manager.num_candidates(), 0);
    assert!(manager.start_feeler(addr(3, 1)));
}

#[test]
fn failed_feeler_dial_ends_the_feeler_and_makes_no_candidate() {
    let mut manager = manager(0, 0);
    assert!(manager.start_feeler(addr(1, 1)));
    manager.dial_failed(addr(1, 1), 0, 1);
    assert!(!manager.has_feeler());
    assert_eq!(manager.num_candidates(), 0);
}

#[test]
fn feeler_is_refused_for_an_address_that_is_dialed_connected_or_a_candidate() {
    let mut manager = manager(8, 8);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(!manager.start_feeler(addr(1, 1)));

    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));
    manager.dial_succeeded(addr(2, 1));
    assert!(!manager.start_feeler(addr(2, 1)));

    assert!(manager.accept_inbound(addr(3, 1)));
    assert!(!manager.start_feeler(addr(3, 1)));

    manager.add_static_peer(addr(4, 1));
    assert!(!manager.start_feeler(addr(4, 1)));
    assert!(!manager.has_feeler());
}

#[test]
fn feeler_address_is_not_dialed_accepted_or_made_a_candidate_meanwhile() {
    let mut manager = manager(8, 8);
    assert!(manager.start_feeler(addr(1, 1)));
    assert!(!manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(!manager.accept_inbound(addr(1, 1)));
    manager.add_candidate(addr(1, 1));
    assert_eq!(manager.num_candidates(), 0);
}

/// A feeler's address that the operator names meanwhile is not lost: it is dialed as a
/// static peer once the feeler ends, however it ends.
#[test]
fn feeler_address_named_static_meanwhile_is_dialed_when_the_feeler_ends() {
    for feeler_connects in [false, true] {
        let mut manager = manager(8, 8);
        assert!(manager.start_feeler(addr(1, 1)));
        manager.add_static_peer(addr(1, 1));
        assert_eq!(dial_addrs(&mut manager, 0), vec![]);
        if feeler_connects {
            manager.dial_succeeded(addr(1, 1));
            manager.disconnected(addr(1, 1), 0);
        } else {
            manager.dial_failed(addr(1, 1), 0, 1);
        }
        assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    }
}

#[test]
fn blocks_only_slots_are_counted_apart_from_those_that_carry_everything() {
    let mut manager = manager_with_blocks_only(1, 1);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::BlocksOnly));
    assert!(manager.is_blocks_only(addr(1, 1)));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::BlocksOnly));
    assert!(!manager.start_book_dial(addr(2, 1), OutboundSlot::BlocksOnly));

    // The slot that carries everything is still free, for a candidate or the book.
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    manager.add_candidate(addr(3, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(3, 1)]);
    assert!(!manager.is_blocks_only(addr(3, 1)));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(!manager.start_book_dial(addr(4, 1), OutboundSlot::FullRelay));

    // And a candidate takes no slot for blocks alone.
    manager.dial_succeeded(addr(1, 1));
    manager.disconnected(addr(1, 1), 0);
    assert!(manager.has_free_outbound_slot(OutboundSlot::BlocksOnly));
    manager.add_candidate(addr(5, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![]);
    assert!(manager.has_free_outbound_slot(OutboundSlot::BlocksOnly));
}

#[test]
fn the_book_is_given_a_slot_that_carries_everything_before_one_for_blocks_alone() {
    let mut manager = manager_with_blocks_only(1, 1);
    assert_eq!(manager.free_book_slot(), Some(OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert_eq!(manager.free_book_slot(), Some(OutboundSlot::BlocksOnly));
    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::BlocksOnly));
    assert_eq!(manager.free_book_slot(), None);

    // A candidate that waits holds the slot that carries everything, and none for blocks
    // alone.
    manager.dial_failed(addr(1, 1), 0, 1);
    manager.add_candidate(addr(3, 1));
    manager.dial_failed(addr(2, 1), 0, 1);
    assert_eq!(manager.free_book_slot(), Some(OutboundSlot::BlocksOnly));
}

#[test]
fn dials_and_outbound_connections_are_told_apart_by_what_they_are_for() {
    let mut manager = manager_with_blocks_only(2, 1);
    let (given, full_relay, blocks_only, feeler) = (addr(1, 1), addr(2, 1), addr(3, 1), addr(4, 1));
    manager.add_static_peer(given);
    assert_eq!(dial_addrs(&mut manager, 0), vec![given]);
    assert!(manager.start_book_dial(full_relay, OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(blocks_only, OutboundSlot::BlocksOnly));
    assert!(manager.start_feeler(feeler));

    assert_eq!(manager.dial_kind(given), DialKind::Given);
    assert_eq!(manager.dial_kind(full_relay), DialKind::FullRelay);
    assert_eq!(manager.dial_kind(blocks_only), DialKind::BlocksOnly);
    assert_eq!(manager.dial_kind(feeler), DialKind::Feeler);
    // A dial is no connection yet.
    assert_eq!(manager.num_full_relay_outbound(), 0);
    assert_eq!(manager.num_blocks_only_outbound(), 0);

    for dialed in [given, full_relay, blocks_only, feeler] {
        manager.dial_succeeded(dialed);
    }
    // The feeler's connection holds no slot and is in neither count.
    assert_eq!(manager.num_full_relay_outbound(), 2);
    assert_eq!(manager.num_blocks_only_outbound(), 1);
    assert_eq!(manager.dial_kind(blocks_only), DialKind::BlocksOnly);
    assert_eq!(manager.dial_kind(feeler), DialKind::Feeler);

    manager.disconnected(blocks_only, 0);
    assert_eq!(manager.num_full_relay_outbound(), 2);
    assert_eq!(manager.num_blocks_only_outbound(), 0);
}

#[test]
fn blocks_only_slot_is_freed_by_a_failed_dial_and_by_a_closed_connection() {
    let mut manager = manager_with_blocks_only(0, 1);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::BlocksOnly));
    manager.dial_failed(addr(1, 1), 0, 1);
    assert!(!manager.is_blocks_only(addr(1, 1)));
    assert_eq!(manager.num_candidates(), 0);

    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::BlocksOnly));
    manager.dial_succeeded(addr(2, 1));
    assert_eq!(manager.num_outbound(), 1);
    manager.disconnected(addr(2, 1), 0);
    assert!(!manager.is_blocks_only(addr(2, 1)));
    assert_eq!(manager.num_candidates(), 0);
    assert!(manager.has_free_outbound_slot(OutboundSlot::BlocksOnly));
}

/// A static peer that was down waits to be dialed again as a candidate, which holds no slot:
/// the book's addresses leave it one, so that it is dialed when its wait is over.
#[test]
fn book_dial_leaves_a_slot_for_each_candidate_that_waits_to_be_dialed() {
    let mut manager = manager(2, 0);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(manager.num_candidates(), 1);

    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(!manager.start_book_dial(addr(3, 1), OutboundSlot::FullRelay));
    assert_eq!(dial_addrs(&mut manager, 5), vec![addr(1, 1)]);
}

#[test]
fn connected_book_address_named_static_is_dialed_again_when_the_connection_closes() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    manager.dial_succeeded(addr(1, 1));
    manager.add_static_peer(addr(1, 1));
    manager.disconnected(addr(1, 1), 100);
    assert_eq!(dial_addrs(&mut manager, 104), vec![]);
    assert_eq!(dial_addrs(&mut manager, 105), vec![addr(1, 1)]);
}

#[test]
fn book_address_named_static_and_removed_while_dialed_is_forgotten_when_the_dial_fails() {
    let mut manager = manager(1, 0);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    manager.add_static_peer(addr(1, 1));
    manager.remove_static_peer(addr(1, 1));
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(not_banned, 10_000), vec![]);
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
}

#[test]
fn connection_for_blocks_alone_leaves_the_slots_that_carry_everything_free() {
    let mut manager = manager_with_blocks_only(1, 1);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::BlocksOnly));
    manager.dial_succeeded(addr(1, 1));
    assert_eq!(manager.num_outbound(), 1);
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
}

/// An address dialed for blocks alone that the operator then names keeps its connection as
/// it is, and is dialed as a static peer, into a slot that carries everything, when it closes.
#[test]
fn blocks_only_address_named_static_carries_everything_from_its_next_connection() {
    let mut manager = manager_with_blocks_only(1, 1);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::BlocksOnly));
    manager.dial_succeeded(addr(1, 1));
    manager.add_static_peer(addr(1, 1));
    assert!(manager.is_blocks_only(addr(1, 1)));
    assert_eq!(dial_addrs(&mut manager, 0), vec![]);

    manager.disconnected(addr(1, 1), 100);
    assert!(!manager.is_blocks_only(addr(1, 1)));
    assert_eq!(dial_addrs(&mut manager, 105), vec![addr(1, 1)]);
    assert!(!manager.is_blocks_only(addr(1, 1)));
    assert!(manager.has_free_outbound_slot(OutboundSlot::BlocksOnly));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
}

#[test]
fn extra_slot_takes_one_book_dial_beyond_the_outbound_slots_while_it_is_allowed() {
    let mut manager = manager(1, 0);
    assert!(!manager.allows_extra_full_relay());
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));

    manager.allow_extra_full_relay(true);
    assert!(manager.allows_extra_full_relay());
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(manager.start_book_dial(addr(2, 1), OutboundSlot::FullRelay));
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(!manager.start_book_dial(addr(3, 1), OutboundSlot::FullRelay));
}

/// Taking the extra slot back closes nothing, and a node with one connection more than
/// slots has no free slot until two of them close.
#[test]
fn extra_slot_taken_back_leaves_its_connection_and_no_slot_free_until_two_close() {
    let mut manager = manager(1, 0);
    manager.allow_extra_full_relay(true);
    for last in [1, 2] {
        assert!(manager.start_book_dial(addr(last, 1), OutboundSlot::FullRelay));
        manager.dial_succeeded(addr(last, 1));
    }

    manager.allow_extra_full_relay(false);
    assert_eq!(manager.num_outbound(), 2);
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    manager.disconnected(addr(2, 1), 0);
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    manager.disconnected(addr(1, 1), 0);
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
}

/// A candidate that waits takes the extra slot before an address of the book does.
#[test]
fn extra_slot_goes_to_a_candidate_that_waits_before_an_address_of_the_book() {
    let mut manager = manager(1, 0);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.add_static_peer(addr(2, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![]);

    manager.allow_extra_full_relay(true);
    assert!(!manager.has_free_outbound_slot(OutboundSlot::FullRelay));
    assert!(!manager.start_book_dial(addr(3, 1), OutboundSlot::FullRelay));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(2, 1)]);
}

#[test]
fn extra_slot_is_none_for_blocks_alone() {
    let mut manager = manager_with_blocks_only(0, 1);
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::BlocksOnly));
    manager.allow_extra_full_relay(true);
    assert!(!manager.has_free_outbound_slot(OutboundSlot::BlocksOnly));
    assert!(manager.has_free_outbound_slot(OutboundSlot::FullRelay));
}

#[test]
fn address_is_from_the_book_from_its_dial_to_the_end_of_its_connection() {
    let mut manager = manager(2, 0);
    assert!(!manager.is_from_book(addr(1, 1)));
    assert!(manager.start_book_dial(addr(1, 1), OutboundSlot::FullRelay));
    assert!(manager.is_from_book(addr(1, 1)));
    manager.dial_succeeded(addr(1, 1));
    assert!(manager.is_from_book(addr(1, 1)));
    manager.disconnected(addr(1, 1), 0);
    assert!(!manager.is_from_book(addr(1, 1)));

    // A candidate the node dials is none of the book's.
    manager.add_candidate(addr(2, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(2, 1)]);
    assert!(!manager.is_from_book(addr(2, 1)));
}
