use super::*;

fn dial_addrs(manager: &mut PeerManager, now: u64) -> Vec<SocketAddr> {
    manager
        .next_dials(now)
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
    manager.add_candidate(addr(1, 1), 0);
    assert_eq!(manager.next_dials(0), vec![(addr(1, 1), 0)]);
    manager.dial_failed(addr(1, 1), 0, 1);
    assert_eq!(manager.next_dials(29), vec![]);
    assert_eq!(manager.next_dials(30), vec![(addr(1, 1), 1)]);
    manager.dial_failed(addr(1, 1), 30, 2);
    assert_eq!(manager.next_dials(209), vec![]);
    assert_eq!(manager.next_dials(210), vec![(addr(1, 1), 2)]);
    manager.dial_failed(addr(1, 1), 210, 3);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(10_000), vec![]);
}

fn addr(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, last], port))
}

fn manager(max_outbound: usize, max_inbound: usize) -> PeerManager {
    PeerManager::new(PeerManagerConfig {
        max_outbound,
        max_inbound,
        ..PeerManagerConfig::default()
    })
}

#[test]
fn a_static_peer_is_dialed_again_at_a_short_interval_and_never_forgotten() {
    let mut manager = manager(8, 8);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(manager.next_dials(0), vec![(addr(1, 1), 0)]);
    // Far more failures than forget a discovered address.
    for failures in 1..=20 {
        let now = u64::from(failures - 1) * 5;
        manager.dial_failed(addr(1, 1), now, failures);
        assert_eq!(manager.next_dials(now + 4), vec![]);
        assert_eq!(manager.next_dials(now + 5), vec![(addr(1, 1), failures)]);
    }
    manager.dial_succeeded(addr(1, 1));
    // After a disconnect too, where a discovered address waits 60 s.
    manager.disconnected(addr(1, 1), 1_000);
    assert_eq!(manager.next_dials(1_004), vec![]);
    assert_eq!(manager.next_dials(1_005), vec![(addr(1, 1), 0)]);
}

#[test]
fn a_configured_endpoint_retries_after_an_inbound_disconnect() {
    let mut manager = manager(2, 2);
    let peer = addr(1, 1);
    let ephemeral_addr = addr(1, 49_152);
    manager.add_static_peer(peer);

    // A different source port leaves the configured candidate queued.
    assert!(manager.accept_inbound(ephemeral_addr, 0));
    assert_eq!(manager.num_candidates(), 1);
    manager.disconnected(ephemeral_addr, 0);

    // An exact match cancels the queued dial and excludes a second inbound connection.
    assert!(manager.accept_inbound(peer, 0));
    assert_eq!(manager.num_candidates(), 0);
    assert!(!manager.accept_inbound(peer, 0));
    manager.disconnected(peer, 1);

    // At the retry deadline, only the endpoint being dialed is busy.
    assert_eq!(manager.next_dials(5), vec![]);
    assert_eq!(manager.next_dials(6), vec![(peer, 0)]);
    assert!(!manager.accept_inbound(peer, 6));
    assert!(manager.accept_inbound(ephemeral_addr, 6));
    manager.disconnected(ephemeral_addr, 6);

    // The established outbound connection still excludes an exact match.
    manager.dial_succeeded(peer);
    assert!(!manager.accept_inbound(peer, 7));
    assert!(manager.accept_inbound(ephemeral_addr, 7));
    manager.disconnected(ephemeral_addr, 7);
    manager.disconnected(peer, 8);
    assert_eq!(manager.num_candidates(), 1);

    // An inbound connection cancels the queued retry. Removal prevents the next one.
    assert!(manager.accept_inbound(peer, 9));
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
    manager.add_candidate(addr(3, 1), 0);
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
    manager.add_candidate(addr(1, 1), 0);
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
        manager.add_candidate(addr(last, 1), 0);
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
    manager.add_candidate(addr(1, 1), 0);
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.dial_failed(addr(1, 1), 0, 8);
    assert_eq!(manager.num_candidates(), 0);
    assert_eq!(manager.next_dials(10_000), vec![]);
}

#[test]
fn known_addresses_are_not_added_twice() {
    let mut manager = manager(8, 8);
    manager.add_candidate(addr(1, 1), 0);
    manager.add_candidate(addr(1, 1), 0);
    assert_eq!(manager.num_candidates(), 1);
    assert_eq!(dial_addrs(&mut manager, 0), vec![addr(1, 1)]);
    manager.add_candidate(addr(1, 1), 0);
    assert_eq!(manager.num_candidates(), 0);
    manager.dial_succeeded(addr(1, 1));
    manager.add_candidate(addr(1, 1), 0);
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
    assert!(manager.accept_inbound(addr(1, 1), 0));
    assert!(manager.accept_inbound(addr(1, 2), 0));
    assert!(!manager.accept_inbound(addr(1, 3), 0));
    // Another IP is not held to it, and a closed connection frees a place.
    assert!(manager.accept_inbound(addr(2, 1), 0));
    manager.disconnected(addr(1, 1), 0);
    assert!(manager.accept_inbound(addr(1, 3), 0));
    // The total cap still applies to the others, and loopback is exempt from the per-IP cap
    // only.
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    for port in 0..10 {
        assert!(manager.accept_inbound(loopback(port), 0));
    }
    assert_eq!(manager.num_inbound(), 3 + 10);
    let mut small = PeerManager::new(PeerManagerConfig {
        max_inbound: 2,
        ..PeerManagerConfig::default()
    });
    assert!(small.accept_inbound(loopback(1), 0));
    assert!(small.accept_inbound(loopback(2), 0));
    assert!(!small.accept_inbound(loopback(3), 0));
}

#[test]
fn by_default_ten_connections_of_one_ip_are_accepted_and_the_eleventh_is_refused() {
    let mut manager = PeerManager::new(PeerManagerConfig::default());
    for port in 1..=10 {
        assert!(manager.accept_inbound(addr(1, port), 0));
    }
    assert!(!manager.accept_inbound(addr(1, 11), 0));
    assert_eq!(manager.num_inbound(), 10);
}

#[test]
fn inbound_cap_and_bans() {
    let mut manager = manager(8, 1);
    assert!(manager.accept_inbound(addr(1, 1), 0));
    assert!(!manager.accept_inbound(addr(2, 1), 0));
    assert_eq!(manager.num_inbound(), 1);
    manager.disconnected(addr(1, 1), 0);
    assert_eq!(manager.num_inbound(), 0);
    assert_eq!(manager.num_candidates(), 0);

    manager.ban(addr(2, 1).ip(), 100);
    assert!(manager.is_banned(addr(2, 1).ip(), 99));
    assert!(!manager.is_banned(addr(2, 1).ip(), 100));
    assert!(!manager.accept_inbound(addr(2, 1), 50));
    assert!(manager.accept_inbound(addr(2, 1), 100));
    manager.add_candidate(addr(2, 2), 50);
    assert_eq!(manager.num_candidates(), 0);
    manager.add_candidate(addr(3, 1), 50);
    manager.ban(addr(3, 1).ip(), 100);
    assert_eq!(manager.num_candidates(), 0);
}

#[test]
fn an_ended_ban_is_forgotten_and_one_in_force_is_kept() {
    let mut manager = manager(8, 8);
    manager.ban(addr(1, 1).ip(), 100);
    manager.ban(addr(2, 1).ip(), 200);
    manager.forget_ended_bans(99);
    assert_eq!(manager.num_bans(), 2);
    // A ban ends at its `until`, which is exclusive.
    manager.forget_ended_bans(100);
    assert_eq!(manager.num_bans(), 1);
    assert!(!manager.is_banned(addr(1, 1).ip(), 100));
    assert!(manager.is_banned(addr(2, 1).ip(), 100));
}

#[test]
fn a_static_peer_named_while_its_ip_is_banned_is_dialed_when_the_ban_ends() {
    let mut manager = manager(8, 8);
    // As after a restart: the ban is known before the configured peers are named.
    manager.ban(addr(1, 1).ip(), 100);
    manager.add_static_peer(addr(1, 1));
    assert_eq!(dial_addrs(&mut manager, 0), vec![]);
    assert_eq!(dial_addrs(&mut manager, 99), vec![]);
    assert_eq!(dial_addrs(&mut manager, 100), vec![addr(1, 1)]);
}

#[test]
fn a_ban_drops_the_discovered_candidates_of_the_ip_and_keeps_its_static_peer() {
    let mut manager = manager(8, 8);
    manager.add_static_peer(addr(1, 1));
    manager.add_candidate(addr(1, 2), 0);
    manager.add_candidate(addr(2, 1), 0);
    manager.ban(addr(1, 1).ip(), 100);
    assert_eq!(manager.num_candidates(), 2);
    // The other IP is dialed at once, the static peer when the ban ends, and the
    // discovered address of the banned IP never.
    assert_eq!(dial_addrs(&mut manager, 99), vec![addr(2, 1)]);
    assert_eq!(dial_addrs(&mut manager, 100), vec![addr(1, 1)]);
    assert_eq!(dial_addrs(&mut manager, 10_000), vec![]);
}

#[test]
fn disconnected_outbound_peer_is_redialed_after_the_reconnect_backoff() {
    let mut manager = manager(8, 8);
    manager.add_candidate(addr(1, 1), 0);
    dial_addrs(&mut manager, 0);
    manager.dial_succeeded(addr(1, 1));
    manager.disconnected(addr(1, 1), 1_000);
    assert_eq!(manager.num_outbound(), 0);
    assert_eq!(dial_addrs(&mut manager, 1_059), vec![]);
    assert_eq!(dial_addrs(&mut manager, 1_060), vec![addr(1, 1)]);
}
