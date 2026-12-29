use super::*;

#[test]
fn new_stats_are_all_zero() {
    assert_eq!(
        DiscoveryStats::default().snapshot(),
        DiscoveryCounts::default()
    );
}

#[test]
fn dials_are_counted_by_kind_and_by_how_they_ended() {
    let stats = DiscoveryStats::default();
    for kind in DialKind::ALL {
        stats.record_dial_started(kind);
    }
    stats.record_dial_started(DialKind::Feeler);
    stats.record_dial_answered(DialKind::FullRelay);
    stats.record_dial_failed(DialKind::Feeler);
    stats.record_dial_failed(DialKind::Feeler);

    let counts = stats.snapshot();
    // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
    assert_eq!(counts.dials_started, [1, 1, 1, 2]);
    assert_eq!(counts.dials_answered, [0, 1, 0, 0]);
    assert_eq!(counts.dials_failed, [0, 0, 0, 2]);
}

#[test]
fn every_kind_has_its_own_name() {
    assert_eq!(
        DialKind::ALL.map(DialKind::name),
        ["given", "full_relay", "blocks_only", "feeler"]
    );
}

#[test]
fn addresses_add_up_over_messages() {
    let stats = DiscoveryStats::default();
    stats.record_addresses_received(1_000, 10, 7);
    stats.record_addresses_received(3, 3, 0);
    stats.record_addresses_sent(23);
    stats.record_addresses_sent(1);
    stats.record_self_announcement();
    stats.record_inbound_refused();
    stats.record_inbound_refused();

    let counts = stats.snapshot();
    assert_eq!(counts.num_addresses_received, 1_003);
    assert_eq!(counts.num_addresses_taken, 13);
    assert_eq!(counts.num_addresses_added, 7);
    assert_eq!(counts.num_addresses_sent, 24);
    assert_eq!(counts.num_self_announcements, 1);
    assert_eq!(counts.num_inbound_refused, 2);
}

#[test]
fn sizes_are_those_last_set() {
    let stats = DiscoveryStats::default();
    stats.set_sizes(DiscoverySizes {
        num_new_addresses: 9,
        num_tried_addresses: 9,
        num_waiting_addresses: 9,
        num_inbound: 9,
        num_full_relay_outbound: 9,
        num_blocks_only_outbound: 9,
    });
    let sizes = DiscoverySizes {
        num_new_addresses: 40,
        num_tried_addresses: 5,
        num_waiting_addresses: 1,
        num_inbound: 12,
        num_full_relay_outbound: 8,
        num_blocks_only_outbound: 2,
    };
    stats.set_sizes(sizes);

    assert_eq!(stats.snapshot().sizes, sizes);
}
