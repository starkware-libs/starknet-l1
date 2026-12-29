use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use proptest::prelude::*;
use starknet_pq_primitives::{DecodeError, Encode, LedgerHash, LedgerHasher};

use crate::address_book::{
    AddressBook, AddressReport, AttemptOutcome, BUCKET_SLOTS, DAY_SECS, Entry, GROUP_PLACE_TAG,
    GoodOutcome, HORIZON_SECS, HOUR_SECS, MAX_NEW_BUCKETS_PER_ADDRESS, MAX_STORED_ATTEMPTS,
    MAX_TRIED_COLLISIONS, MIN_FAIL_SECS, NEW_BUCKETS_PER_SOURCE_GROUP, NEW_SLOT_TAG,
    NUM_NEW_BUCKETS, NUM_TRIED_BUCKETS, Placement, REPLACEMENT_SECS, SelectFrom, TEST_WINDOW_SECS,
    TRIED_BUCKETS_PER_GROUP,
};
use crate::address_policy::AddressPolicy;
use crate::book_key::BookKey;
use crate::peer_address::PeerAddress;
use crate::seen_address::SeenAddress;

/// The clock of the tests, far enough from the epoch that no time before it underflows.
const NOW: u64 = 1_800_000_000;
/// A `random` that grants every extra bucket.
const GRANTS: u64 = 0;
/// A `random` that grants no extra bucket.
const DENIES: u64 = 1;

/// A random number whose 30 high bits are `draw`, the part a selection compares to a chance.
const fn chance_draw(draw: u64) -> u64 {
    draw << 34
}

#[test]
fn tables_have_bitcoin_core_dimensions() {
    let book = book();
    assert_eq!(book.new_slots.len(), 1_024 * 64);
    assert_eq!(book.tried_slots.len(), 256 * 64);
    assert_eq!(
        (NUM_NEW_BUCKETS, NUM_TRIED_BUCKETS, BUCKET_SLOTS),
        (1_024, 256, 64)
    );
}

#[test]
fn adds_reported_address_to_new_table() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    assert!(book.contains(peer));
    assert_eq!((book.num_new(), book.num_tried()), (1, 0));
    assert_eq!(new_slot_indexes(&book, peer).len(), 1);
    assert_consistent(&book);
}

#[test]
fn refuses_address_the_policy_refuses() {
    let mut book = book();
    let private_address = address("10.0.0.1:9000");
    assert!(!add_from(&mut book, private_address, source(1)));
    assert!(!book.contains(private_address));
    assert_eq!(book.num_new(), 0);
}

#[test]
fn private_network_book_takes_loopback_addresses() {
    let mut book = AddressBook::new(BookKey::new([7; 32]), AddressPolicy::PrivateNetwork);
    let first = address("127.0.0.1:9000");
    let second = address("127.0.0.1:9001");
    assert!(add_from(&mut book, first, second));
    assert!(add_from(&mut book, second, first));
    assert_eq!(book.num_new(), 2);
    assert_consistent(&book);
}

#[test]
fn ages_relayed_address_by_the_time_penalty() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW,
            source: source(1),
            time_penalty_secs: 2 * HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, peer).last_seen, NOW - 2 * HOUR_SECS);
}

#[test]
fn does_not_age_address_that_reports_itself() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW,
            source: peer,
            time_penalty_secs: 2 * HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, peer).last_seen, NOW);
}

#[test]
fn penalty_larger_than_the_time_ages_to_the_epoch() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: 100,
            source: source(1),
            time_penalty_secs: 101
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, peer).last_seen, 0);
}

#[test]
fn same_source_reporting_again_takes_no_slot() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    let slots_before = new_slot_indexes(&book, peer);
    // More than an hour fresher, so the stored time moves to the report's, which is then no
    // later than the stored time.
    assert!(!book.add(
        AddressReport {
            address: peer,
            last_seen: NOW,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(new_slot_indexes(&book, peer), slots_before);
    assert_eq!(entry(&book, peer).last_seen, NOW);
    assert_consistent(&book);
}

/// A terrible address reported onto the slot it holds is no occupant to replace: it keeps
/// its slot and what the book knows of it.
#[test]
fn terrible_address_reported_onto_its_own_slot_keeps_its_history() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    let stale_last_seen = NOW - HORIZON_SECS - DAY_SECS;
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: stale_last_seen,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW - HOUR_SECS,
        GRANTS
    ));
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW - HOUR_SECS);
    let before = entry(&book, peer).clone();
    assert!(before.is_terrible(NOW));
    assert_eq!(before.num_attempts, 1);
    // A second later than the stored time: past the freshness check, too little to move the
    // stored time, and onto the same slot, since the source is the same.
    assert!(!book.add(
        AddressReport {
            address: peer,
            last_seen: stale_last_seen + 1,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(*entry(&book, peer), before);
    assert_consistent(&book);
}

#[test]
fn report_seen_more_than_ten_minutes_ahead_counts_as_five_days_old() {
    let mut book = book();
    let believed_peer = in_group(1, 0, 1);
    let unbelieved_peer = in_group(1, 0, 2);
    assert!(book.add(
        AddressReport {
            address: believed_peer,
            last_seen: NOW + 600,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, believed_peer).last_seen, NOW + 600);
    assert!(book.add(
        AddressReport {
            address: unbelieved_peer,
            last_seen: NOW + 601,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, unbelieved_peer).last_seen, NOW - 5 * DAY_SECS);
    // The time penalty comes off the age the report is given.
    let relayed_peer = in_group(1, 0, 3);
    assert!(book.add(
        AddressReport {
            address: relayed_peer,
            last_seen: u64::MAX,
            source: source(1),
            time_penalty_secs: HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(
        entry(&book, relayed_peer).last_seen,
        NOW - 5 * DAY_SECS - HOUR_SECS
    );
}

/// Freshness is judged on the time as reported: a relayed report as late as the first, which
/// the penalty aged in the book, is one more source of the address.
#[test]
fn relayed_report_as_late_as_the_first_adds_a_bucket_from_another_source() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW,
            source: source(1),
            time_penalty_secs: HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, peer).last_seen, NOW - HOUR_SECS);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW,
            source: source(2),
            time_penalty_secs: HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(new_slot_indexes(&book, peer).len(), 2);
    assert_eq!(entry(&book, peer).last_seen, NOW - HOUR_SECS);
    assert_consistent(&book);
}

#[test]
fn report_no_fresher_than_the_stored_time_takes_no_slot() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    assert!(!add_from(&mut book, peer, source(2)));
    assert_eq!(new_slot_indexes(&book, peer).len(), 1);
}

/// The stored time moves only when a report is more than an hour fresher, for an address
/// reported as seen within a day.
#[test]
fn stored_time_follows_recent_reports_in_steps_of_an_hour() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    let stored_last_seen = NOW - 2 * HOUR_SECS;
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        DENIES
    ));
    book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen + HOUR_SECS,
            source: source(1),
            time_penalty_secs: 0,
        },
        NOW,
        DENIES,
    );
    assert_eq!(entry(&book, peer).last_seen, stored_last_seen);
    book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen + HOUR_SECS + 1,
            source: source(1),
            time_penalty_secs: 0,
        },
        NOW,
        DENIES,
    );
    assert_eq!(
        entry(&book, peer).last_seen,
        stored_last_seen + HOUR_SECS + 1
    );
}

/// For an address reported as seen a day ago or more, the step is a day.
#[test]
fn stored_time_follows_old_reports_in_steps_of_a_day() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    let stored_last_seen = NOW - 3 * DAY_SECS;
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        DENIES
    ));
    book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen + DAY_SECS,
            source: source(1),
            time_penalty_secs: 0,
        },
        NOW,
        DENIES,
    );
    assert_eq!(entry(&book, peer).last_seen, stored_last_seen);
    book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen + DAY_SECS + 1,
            source: source(1),
            time_penalty_secs: 0,
        },
        NOW,
        DENIES,
    );
    assert_eq!(
        entry(&book, peer).last_seen,
        stored_last_seen + DAY_SECS + 1
    );
}

/// A report seen exactly a day ago is an old one: its step is a day, not an hour.
#[test]
fn report_seen_exactly_a_day_ago_moves_the_stored_time_by_the_step_of_a_day() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    let stored_last_seen = NOW - DAY_SECS - 2 * HOUR_SECS;
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: stored_last_seen,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        DENIES
    ));
    // Two hours fresher: more than the step of an hour, less than the step of a day.
    book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: 0,
        },
        NOW,
        DENIES,
    );
    assert_eq!(entry(&book, peer).last_seen, stored_last_seen);
    // A second less than a day ago, the step is an hour.
    book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS + 1,
            source: source(1),
            time_penalty_secs: 0,
        },
        NOW,
        DENIES,
    );
    assert_eq!(entry(&book, peer).last_seen, NOW - DAY_SECS + 1);
}

#[test]
fn another_source_adds_a_bucket_when_the_draw_grants_it() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    // One bucket held: the draw must be even.
    assert!(!book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS + 1,
            source: source(2),
            time_penalty_secs: 0
        },
        NOW,
        1
    ));
    assert_eq!(new_slot_indexes(&book, peer).len(), 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS + 2,
            source: source(2),
            time_penalty_secs: 0
        },
        NOW,
        2
    ));
    assert_eq!(new_slot_indexes(&book, peer).len(), 2);
    // Two buckets held: the draw must be a multiple of four.
    assert!(!book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS + 3,
            source: source(3),
            time_penalty_secs: 0
        },
        NOW,
        2
    ));
    assert_eq!(new_slot_indexes(&book, peer).len(), 2);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS + 4,
            source: source(3),
            time_penalty_secs: 0
        },
        NOW,
        4
    ));
    assert_eq!(new_slot_indexes(&book, peer).len(), 3);
    assert_consistent(&book);
}

#[test]
fn address_holds_at_most_eight_new_buckets() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    let mut num_granted = 0;
    for group in 0..=255 {
        if book.add(
            AddressReport {
                address: peer,
                // Each report a second fresher than the one before.
                last_seen: NOW - DAY_SECS + 1 + u64::from(group),
                source: source(group),
                time_penalty_secs: 0,
            },
            NOW,
            GRANTS,
        ) {
            num_granted += 1;
        }
    }
    assert_eq!(num_granted, MAX_NEW_BUCKETS_PER_ADDRESS);
    assert_eq!(new_slot_indexes(&book, peer).len(), 8);
    assert_consistent(&book);
}

#[test]
fn occupant_that_is_not_terrible_keeps_its_slot() {
    let mut book = book();
    let (occupant, newcomer) = new_slot_collision(&book, source(1));
    assert!(add_from(&mut book, occupant, source(1)));
    assert!(!add_from(&mut book, newcomer, source(1)));
    assert!(book.contains(occupant));
    assert!(!book.contains(newcomer));
    assert_eq!(book.num_new(), 1);
    assert_consistent(&book);
}

#[test]
fn terrible_occupant_gives_its_slot_and_is_forgotten() {
    let mut book = book();
    let (occupant, newcomer) = new_slot_collision(&book, source(1));
    // Not seen for longer than the horizon.
    assert!(book.add(
        AddressReport {
            address: occupant,
            last_seen: NOW - HORIZON_SECS - 1,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert!(add_from(&mut book, newcomer, source(1)));
    assert!(!book.contains(occupant));
    assert!(book.contains(newcomer));
    assert_eq!(book.num_new(), 1);
    assert_consistent(&book);
}

#[test]
fn occupant_with_another_bucket_gives_one_to_an_address_with_none() {
    let mut book = book();
    let (occupant, newcomer) = new_slot_collision(&book, source(1));
    assert!(book.add(
        AddressReport {
            address: occupant,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    // A second bucket for the occupant, from the first source that gives it another one.
    let second_source = (2..=255)
        .map(source)
        .find(|candidate| {
            book.new_slot_index(occupant, book.policy.group(*candidate)) / BUCKET_SLOTS
                != new_slot_indexes(&book, occupant)[0] / BUCKET_SLOTS
        })
        .unwrap();
    assert!(book.add(
        AddressReport {
            address: occupant,
            last_seen: NOW - DAY_SECS + 1,
            source: second_source,
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(new_slot_indexes(&book, occupant).len(), 2);

    assert!(add_from(&mut book, newcomer, source(1)));
    assert_eq!(new_slot_indexes(&book, occupant).len(), 1);
    assert!(book.contains(newcomer));
    assert_eq!(book.num_new(), 2);
    assert_consistent(&book);
}

#[test]
fn mark_good_moves_address_to_tried_table() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    let new_slots = new_slot_indexes(&book, peer);
    assert_eq!(book.mark_good(peer, NOW + 5), GoodOutcome::MovedToTried);
    assert_eq!((book.num_new(), book.num_tried()), (0, 1));
    assert_eq!(book.new_slots[new_slots[0]], None);
    let moved_entry = entry(&book, peer);
    assert_eq!(moved_entry.placement, Placement::Tried);
    assert_eq!(moved_entry.last_success, Some(NOW + 5));
    assert_eq!(moved_entry.last_try, Some(NOW + 5));
    // A connection does not refresh the time a node tells its peers.
    assert_eq!(moved_entry.last_seen, NOW);
    assert_consistent(&book);
}

#[test]
fn mark_good_of_unknown_address_changes_nothing() {
    let mut book = book();
    assert_eq!(book.mark_good(in_group(1, 0, 1), NOW), GoodOutcome::Unknown);
    assert_eq!((book.num_new(), book.num_tried()), (0, 0));
}

#[test]
fn mark_good_of_tried_address_keeps_it_and_records_the_success() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    assert_eq!(book.mark_good(peer, NOW), GoodOutcome::MovedToTried);
    assert_eq!(book.mark_good(peer, NOW + 9), GoodOutcome::AlreadyTried);
    assert_eq!(entry(&book, peer).last_success, Some(NOW + 9));
    assert_eq!(book.num_tried(), 1);
    assert_consistent(&book);
}

#[test]
fn mark_good_leaves_address_in_new_table_when_its_tried_slot_is_taken() {
    let mut book = book();
    let (occupant, newcomer) = tried_slot_collision(&book);
    assert!(add_from(&mut book, occupant, source(1)));
    assert!(add_from(&mut book, newcomer, source(2)));
    assert_eq!(book.mark_good(occupant, NOW), GoodOutcome::MovedToTried);
    assert_eq!(
        book.mark_good(newcomer, NOW + 1),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    assert_eq!(new_slot_indexes(&book, newcomer).len(), 1);
    assert_eq!(entry(&book, newcomer).last_success, Some(NOW + 1));
    assert_eq!((book.num_new(), book.num_tried()), (1, 1));
    assert_consistent(&book);
}

#[test]
fn tried_address_takes_no_slot_of_the_new_table() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(book.mark_good(peer, NOW), GoodOutcome::MovedToTried);
    // Later than the stored time, which the penalty keeps behind it: the report is fresh,
    // and is refused for the table the address is in.
    assert!(!book.add(
        AddressReport {
            address: peer,
            last_seen: NOW,
            source: source(2),
            time_penalty_secs: 2 * HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(entry(&book, peer).last_seen, NOW - 2 * HOUR_SECS);
    assert_eq!((book.num_new(), book.num_tried()), (0, 1));
    assert_consistent(&book);
}

#[test]
fn mark_attempt_counts_one_failure_until_a_connection_works() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    let other = in_group(2, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    assert!(add_from(&mut book, other, source(1)));

    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 1);
    assert_eq!(entry(&book, peer).num_attempts, 1);
    // No connection worked since: the node may be offline, so this one does not count.
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 2);
    assert_eq!(entry(&book, peer).num_attempts, 1);
    assert_eq!(entry(&book, peer).last_try, Some(NOW + 2));

    assert_eq!(book.mark_good(other, NOW + 3), GoodOutcome::MovedToTried);
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 4);
    assert_eq!(entry(&book, peer).num_attempts, 2);
}

/// A connection that worked to an address the book does not hold still shows the node is
/// online, so the next failed attempt counts.
#[test]
fn mark_good_of_unknown_address_lets_a_failed_attempt_count_again() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 1);
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 2);
    assert_eq!(entry(&book, peer).num_attempts, 1);
    assert_eq!(
        book.mark_good(in_group(2, 0, 1), NOW + 3),
        GoodOutcome::Unknown
    );
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 4);
    assert_eq!(entry(&book, peer).num_attempts, 2);
}

/// A failed attempt counted in the second of a connection that worked stands for those after
/// it, and the next second's connection lets one count again.
#[test]
fn failed_attempt_counted_in_the_second_of_a_success_stands_for_later_ones() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW);
    assert_eq!(book.mark_good(in_group(2, 0, 1), NOW), GoodOutcome::Unknown);
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW);
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 1);
    assert_eq!(entry(&book, peer).num_attempts, 1);
    assert_eq!(
        book.mark_good(in_group(2, 0, 1), NOW + 1),
        GoodOutcome::Unknown
    );
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 2);
    assert_eq!(entry(&book, peer).num_attempts, 2);
}

#[test]
fn mark_attempt_of_unknown_address_changes_nothing() {
    let mut book = book();
    book.mark_attempt(in_group(1, 0, 1), AttemptOutcome::Failed, NOW);
    assert_eq!((book.num_new(), book.num_tried()), (0, 0));
    assert!(!book.contains(in_group(1, 0, 1)));
}

#[test]
fn mark_attempt_that_does_not_count_records_the_try_alone() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    book.mark_attempt(peer, AttemptOutcome::Inconclusive, NOW + 1);
    assert_eq!(entry(&book, peer).num_attempts, 0);
    assert_eq!(entry(&book, peer).last_try, Some(NOW + 1));
    assert_eq!(entry(&book, peer).last_counted_attempt, None);
}

#[test]
fn mark_good_forgets_failed_attempts() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW + 1);
    assert_eq!(book.mark_good(peer, NOW + 2), GoodOutcome::MovedToTried);
    assert_eq!(entry(&book, peer).num_attempts, 0);
}

#[test]
fn fresh_address_is_not_terrible() {
    assert!(!fresh_entry().is_terrible(NOW));
}

#[test]
fn address_seen_more_than_ten_minutes_ahead_is_terrible() {
    let mut entry = fresh_entry();
    entry.last_seen = NOW + 600;
    assert!(!entry.is_terrible(NOW));
    entry.last_seen = NOW + 601;
    assert!(entry.is_terrible(NOW));
}

#[test]
fn address_not_seen_for_more_than_thirty_days_is_terrible() {
    let mut entry = fresh_entry();
    entry.last_seen = NOW - 30 * DAY_SECS;
    assert!(!entry.is_terrible(NOW));
    entry.last_seen = NOW - 30 * DAY_SECS - 1;
    assert!(entry.is_terrible(NOW));
}

#[test]
fn address_tried_three_times_without_ever_answering_is_terrible() {
    let mut entry = fresh_entry();
    entry.num_attempts = 2;
    assert!(!entry.is_terrible(NOW));
    entry.num_attempts = 3;
    assert!(entry.is_terrible(NOW));
}

#[test]
fn address_that_failed_ten_times_since_a_success_over_a_week_ago_is_terrible() {
    let mut entry = fresh_entry();
    entry.last_success = Some(NOW - MIN_FAIL_SECS - 1);
    entry.num_attempts = 9;
    assert!(!entry.is_terrible(NOW));
    entry.num_attempts = 10;
    assert!(entry.is_terrible(NOW));
    // A success a week ago to the second is recent enough.
    entry.last_success = Some(NOW - MIN_FAIL_SECS);
    assert!(!entry.is_terrible(NOW));
}

#[test]
fn address_tried_in_the_last_minute_is_never_terrible() {
    let mut entry = fresh_entry();
    entry.num_attempts = 3;
    entry.last_try = Some(NOW - 60);
    assert!(!entry.is_terrible(NOW));
    entry.last_try = Some(NOW - 61);
    assert!(entry.is_terrible(NOW));
}

/// With one source group, addresses of 16,384 groups reach the buckets the source group has
/// and no other: 64 draws among the 1,024 buckets, of which some coincide under this key.
#[test]
fn one_source_group_fills_exactly_its_new_buckets() {
    let book = book();
    let source_group = book.policy.group(source(1));
    let buckets: BTreeSet<usize> = (11..=74)
        .flat_map(|first| (0..=255).map(move |second| Ipv4Addr::new(first, second, 0, 1)))
        .map(|ip| PeerAddress::new(SocketAddr::new(IpAddr::V4(ip), 9000)))
        .map(|peer| book.new_slot_index(peer, source_group) / BUCKET_SLOTS)
        .collect();
    assert_eq!(buckets.len(), 63);
}

/// The 65,024 addresses of one /16 reach every one of the 8 tried buckets the group has,
/// and no other.
#[test]
fn one_group_fills_exactly_its_8_tried_buckets() {
    let book = book();
    let buckets: BTreeSet<usize> = (0..=255)
        .flat_map(|third| (1..=254).map(move |fourth| in_group(1, third, fourth)))
        .map(|peer| book.tried_slot_index(peer) / BUCKET_SLOTS)
        .collect();
    assert_eq!(buckets.len(), 8);
}

#[test]
fn another_key_places_an_address_elsewhere() {
    let peer = in_group(1, 0, 1);
    let source_group = book().policy.group(source(1));
    assert_eq!(
        [
            book_with_key(7).new_slot_index(peer, source_group),
            book_with_key(8).new_slot_index(peer, source_group),
            book_with_key(7).tried_slot_index(peer),
            book_with_key(8).tried_slot_index(peer),
        ],
        [55_982, 43_447, 3_075, 7_097]
    );
}

#[test]
fn select_from_empty_book_gives_none() {
    assert_eq!(
        book().select(SelectFrom::EitherTable, NOW, &mut draws(&[])),
        None
    );
    assert_eq!(
        book().select(SelectFrom::NewTable, NOW, &mut draws(&[])),
        None
    );
}

#[test]
fn select_of_new_addresses_only_passes_over_the_tried_table() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    assert_eq!(book.mark_good(peer, NOW), GoodOutcome::MovedToTried);
    assert_eq!(
        book.select(SelectFrom::NewTable, NOW + HOUR_SECS, &mut draws(&[])),
        None
    );
    // A bucket, a first slot, and a draw against the chance.
    assert_eq!(
        book.select(
            SelectFrom::EitherTable,
            NOW + HOUR_SECS,
            &mut draws(&[0, 0, 0])
        ),
        Some(peer)
    );
}

#[test]
fn select_takes_the_table_by_its_first_number_when_both_hold_addresses() {
    let mut book = book();
    let tried = in_group(1, 0, 1);
    let new = in_group(2, 0, 1);
    assert!(add_from(&mut book, tried, source(1)));
    assert!(add_from(&mut book, new, source(1)));
    assert_eq!(book.mark_good(tried, NOW), GoodOutcome::MovedToTried);
    let later = NOW + HOUR_SECS;
    assert_eq!(
        book.select(SelectFrom::EitherTable, later, &mut draws(&[0, 0, 0, 0])),
        Some(tried)
    );
    assert_eq!(
        book.select(SelectFrom::EitherTable, later, &mut draws(&[1, 0, 0, 0])),
        Some(new)
    );
    assert_eq!(
        book.select(SelectFrom::NewTable, later, &mut draws(&[0, 0, 0])),
        Some(new)
    );
}

#[test]
fn select_finds_the_address_of_a_bucket_from_any_first_slot() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    // The address is in slot 46 of its bucket: the search meets it first when it starts
    // there, and last, after the 63 other slots, when it starts at 47.
    assert_eq!(new_slot_indexes(&book, peer)[0] % BUCKET_SLOTS, 46);
    for first_slot in [0, 1, 46, 47, 63] {
        assert_eq!(
            book.select(
                SelectFrom::EitherTable,
                NOW,
                &mut draws(&[0, first_slot, 0])
            ),
            Some(peer)
        );
    }
}

#[test]
fn select_takes_an_address_when_the_draw_is_below_its_chance() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    book.mark_attempt(peer, AttemptOutcome::Failed, NOW);
    // One failed attempt, over ten minutes ago: a chance of 0.66, 708,669,603 in 2^30.
    let later = NOW + HOUR_SECS;
    assert_eq!(
        book.select(
            SelectFrom::EitherTable,
            later,
            &mut draws(&[0, 0, chance_draw(708_669_602)])
        ),
        Some(peer)
    );
    // Passed over at its chance, and taken the next time, when the chance is a fifth more.
    let numbers = [
        0,
        0,
        chance_draw(708_669_603),
        0,
        0,
        chance_draw(850_403_522),
    ];
    let mut num_drawn = 0;
    let selected = book.select(SelectFrom::EitherTable, later, &mut || {
        num_drawn += 1;
        numbers[num_drawn - 1]
    });
    assert_eq!(selected, Some(peer));
    assert_eq!(num_drawn, 6);
}

/// The least likely address, tried a moment ago after more failures than lower its chance, is
/// still given after a bounded number of draws, however high every draw is.
#[test]
fn select_gives_the_least_likely_address_within_a_bound() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    book.entries.get_mut(&peer).unwrap().num_attempts = 100;
    book.entries.get_mut(&peer).unwrap().last_try = Some(NOW);
    let mut num_draws = 0;
    let selected = book.select(SelectFrom::EitherTable, NOW, &mut || {
        assert!(num_draws < 135, "the selection drew a 136th number");
        num_draws += 1;
        u64::MAX
    });
    assert_eq!(selected, Some(peer));
    // Three numbers each of the 45 times the one address is met: the chance grows by a fifth
    // 44 times.
    assert_eq!(num_draws, 135);
}

#[test]
fn selection_chance_falls_by_a_third_with_each_of_eight_failed_attempts() {
    let mut entry = fresh_entry();
    let chances = [
        1_073_741_824,
        708_669_603,
        467_721_937,
        308_696_478,
        203_739_675,
        134_468_185,
        88_749_002,
        58_574_341,
        38_659_065,
        38_659_065,
    ];
    for (num_attempts, chance) in (0..).zip(chances) {
        entry.num_attempts = num_attempts;
        assert_eq!(
            entry.selection_chance(NOW),
            chance,
            "{num_attempts} attempts"
        );
    }
}

#[test]
fn selection_chance_is_a_hundredth_within_ten_minutes_of_a_try() {
    let mut entry = fresh_entry();
    entry.last_try = Some(NOW - 599);
    assert_eq!(entry.selection_chance(NOW), 10_737_418);
    entry.last_try = Some(NOW - 600);
    assert_eq!(entry.selection_chance(NOW), 1_073_741_824);
}

#[test]
fn mark_good_remembers_once_an_address_whose_tried_slot_is_taken() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    assert_eq!(
        book.mark_good(newcomer, NOW + 2),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    assert_waiting(&book, occupant, newcomer);
    assert_eq!(book.num_waiting(), 1);
    assert_eq!(book.select_tried_collision(0), Some(occupant));
    assert_eq!(book.select_tried_collision(u64::MAX), Some(occupant));
    assert_eq!(book.awaited_occupants().collect::<Vec<_>>(), [occupant]);
}

#[test]
fn select_tried_collision_gives_none_when_no_address_waits() {
    let book = book();
    assert_eq!(book.num_waiting(), 0);
    assert_eq!(book.select_tried_collision(0), None);
    assert_eq!(book.awaited_occupants().count(), 0);
}

#[test]
fn eleventh_address_whose_tried_slot_is_taken_does_not_wait() {
    let mut book = book();
    let (occupant, newcomer) = tried_slot_collision(&book);
    assert!(add_from(&mut book, occupant, source(1)));
    assert!(add_from(&mut book, newcomer, source(2)));
    assert_eq!(book.mark_good(occupant, NOW), GoodOutcome::MovedToTried);
    // Ten that wait already, which this test asks nothing else of.
    let waiting: Vec<PeerAddress> = (1..=10).map(|fourth| in_group(3, 0, fourth)).collect();
    book.tried_collisions.clone_from(&waiting);
    assert_eq!(
        book.mark_good(newcomer, NOW + 1),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    assert_eq!(book.tried_collisions, waiting);
}

/// An answer within four hours outranks a failed try within them.
#[test]
fn occupant_that_answered_within_four_hours_keeps_its_slot() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    book.mark_attempt(occupant, AttemptOutcome::Failed, NOW + 2);
    book.resolve_collisions(NOW + REPLACEMENT_SECS - 1);
    assert_eq!(entry(&book, occupant).placement, Placement::Tried);
    assert_eq!(new_slot_indexes(&book, newcomer).len(), 1);
    assert_eq!(book.tried_collisions, []);
    assert_consistent(&book);
}

/// Four hours after the occupant last answered and was last tried, nothing says it is alive,
/// and the newcomer has waited longer than the test window.
#[test]
fn occupant_not_tested_within_the_window_loses_its_slot() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    book.resolve_collisions(NOW + REPLACEMENT_SECS);
    assert_replaced(&book, occupant, newcomer);
}

#[test]
fn newcomer_waits_for_the_test_window_before_taking_an_untested_slot() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    let answered = NOW + REPLACEMENT_SECS;
    assert_eq!(
        book.mark_good(newcomer, answered),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    book.resolve_collisions(answered + TEST_WINDOW_SECS);
    assert_waiting(&book, occupant, newcomer);
    book.resolve_collisions(answered + TEST_WINDOW_SECS + 1);
    assert_replaced(&book, occupant, newcomer);
}

#[test]
fn occupant_that_failed_its_test_loses_its_slot() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    let tested = NOW + REPLACEMENT_SECS + HOUR_SECS;
    assert_eq!(
        book.mark_good(newcomer, tested),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    book.resolve_collisions(tested);
    assert_waiting(&book, occupant, newcomer);
    book.mark_attempt(occupant, AttemptOutcome::Failed, tested);
    book.resolve_collisions(tested);
    assert_replaced(&book, occupant, newcomer);
}

/// A try the node gave up on for its own reasons is no test: the newcomer waits out the
/// window as for an occupant never tried.
#[test]
fn inconclusive_try_of_the_occupant_does_not_cost_it_its_slot() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    let tested = NOW + REPLACEMENT_SECS + HOUR_SECS;
    assert_eq!(
        book.mark_good(newcomer, tested),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    book.mark_attempt(occupant, AttemptOutcome::Inconclusive, tested);
    book.resolve_collisions(tested + TEST_WINDOW_SECS);
    assert_waiting(&book, occupant, newcomer);
    book.resolve_collisions(tested + TEST_WINDOW_SECS + 1);
    assert_replaced(&book, occupant, newcomer);
}

/// A failure from before the newcomer answered counts against the occupant and is no test:
/// it may be the first of a time the node was offline. The test is a try made since the
/// newcomer answered.
#[test]
fn failed_try_from_before_the_newcomer_answered_is_no_test() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    let failed = NOW + REPLACEMENT_SECS + HOUR_SECS;
    book.mark_attempt(occupant, AttemptOutcome::Failed, failed);
    assert_eq!(entry(&book, occupant).num_attempts, 1);
    assert_eq!(
        book.mark_good(newcomer, failed + 1),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    book.resolve_collisions(failed + 2);
    assert_waiting(&book, occupant, newcomer);
    book.mark_attempt(occupant, AttemptOutcome::Failed, failed + 3);
    book.resolve_collisions(failed + 3);
    assert_replaced(&book, occupant, newcomer);
}

#[test]
fn occupant_that_passed_its_test_keeps_its_slot() {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    let tested = NOW + REPLACEMENT_SECS + HOUR_SECS;
    assert_eq!(book.mark_good(occupant, tested), GoodOutcome::AlreadyTried);
    book.resolve_collisions(tested + 61);
    assert_eq!(entry(&book, occupant).placement, Placement::Tried);
    assert_eq!(new_slot_indexes(&book, newcomer).len(), 1);
    assert_eq!(book.tried_collisions, []);
    assert_consistent(&book);
}

#[test]
fn address_forgotten_while_it_waits_no_longer_waits() {
    let (mut book, _, newcomer) = book_with_tried_collision();
    book.clear_new_slot(new_slot_indexes(&book, newcomer)[0]);
    assert!(!book.contains(newcomer));
    assert_eq!(book.tried_collisions, []);
    book.resolve_collisions(NOW + DAY_SECS);
    assert_consistent(&book);
}

/// An address that takes a slot untested counts as having answered then, so a second address
/// that waits for the same slot does not take it in the same pass.
#[test]
fn second_address_that_waits_for_a_slot_does_not_replace_the_first() {
    let mut book = book();
    let (occupant, first) = tried_slot_collision(&book);
    let tried_slot = book.tried_slot_index(occupant);
    let second = (0..=255)
        .flat_map(|third| (1..=255).map(move |fourth| in_group(1, third, fourth)))
        .filter(|candidate| ![occupant, first].contains(candidate))
        .find(|candidate| book.tried_slot_index(*candidate) == tried_slot)
        .expect("65,280 addresses of a group with 512 tried slots hold a third for one slot");
    for (peer, source_group) in [(occupant, 1), (first, 2), (second, 3)] {
        assert!(add_from(&mut book, peer, source(source_group)));
    }
    assert_eq!(book.mark_good(occupant, NOW), GoodOutcome::MovedToTried);
    for waiting in [first, second] {
        assert_eq!(
            book.mark_good(waiting, NOW + 1),
            GoodOutcome::TriedSlotTaken { occupant }
        );
    }
    let settled = NOW + REPLACEMENT_SECS;
    book.resolve_collisions(settled);
    assert_eq!(entry(&book, first).placement, Placement::Tried);
    assert_eq!(entry(&book, first).last_success, Some(settled));
    assert_eq!(new_slot_indexes(&book, second).len(), 1);
    assert_eq!(new_slot_indexes(&book, occupant).len(), 1);
    assert_eq!((book.num_new(), book.num_tried()), (2, 1));
    assert_eq!(book.tried_collisions, []);
    assert_consistent(&book);
}

/// An occupant sent back to the new table takes its slot there from an address that waits for
/// a tried slot of its own: the book forgets that address before its turn in the same pass.
#[test]
fn address_evicted_from_the_new_table_during_a_pass_is_skipped() {
    let (mut book, occupant, newcomer, squatter) = book_with_squatter();
    // Pushed after the newcomer, so its turn comes second.
    book.tried_collisions.push(squatter);
    book.resolve_collisions(NOW + REPLACEMENT_SECS);
    assert!(!book.contains(squatter));
    assert_replaced(&book, occupant, newcomer);
}

/// The address an evicted occupant finds in its slot of the new table gives way to it.
#[test]
fn evicted_occupant_takes_its_new_slot_from_the_address_there() {
    let (mut book, occupant, newcomer, squatter) = book_with_squatter();
    book.resolve_collisions(NOW + REPLACEMENT_SECS);
    assert!(!book.contains(squatter));
    assert_replaced(&book, occupant, newcomer);
}

#[test]
fn shares_nothing_of_an_empty_book() {
    assert_eq!(book().addresses_to_share(1_000, NOW, &mut draws(&[])), []);
}

/// On the internet a node tells 23 in 100 of the addresses it holds, rounded down.
#[test]
fn internet_book_shares_23_percent_of_its_addresses() {
    for (num_addresses, num_shared) in [(4, 0), (5, 1), (99, 22), (100, 23)] {
        let (book, peers) = book_of(AddressPolicy::Internet, num_addresses);
        let shared_addresses = book.addresses_to_share(1_000, NOW, &mut random_numbers(1));
        assert_eq!(shared_addresses.len(), num_shared, "of {num_addresses}");
        let distinct_addresses = addresses_of(&shared_addresses);
        assert_eq!(distinct_addresses.len(), num_shared);
        assert!(distinct_addresses.is_subset(&peers.iter().copied().collect()));
    }
}

#[test]
fn private_network_book_shares_every_address() {
    let (book, peers) = book_of(AddressPolicy::PrivateNetwork, 3);
    // One number an address.
    let shared_addresses = book.addresses_to_share(1_000, NOW, &mut draws(&[0, 0, 0]));
    assert_eq!(shared_addresses.len(), 3);
    assert_eq!(
        addresses_of(&shared_addresses),
        peers.iter().copied().collect()
    );
}

#[test]
fn shares_at_most_the_number_asked_for() {
    let (book, peers) = book_of(AddressPolicy::PrivateNetwork, 10);
    let shared_addresses = book.addresses_to_share(4, NOW, &mut random_numbers(1));
    assert_eq!(shared_addresses.len(), 4);
    let distinct_addresses = addresses_of(&shared_addresses);
    assert_eq!(distinct_addresses.len(), 4);
    assert!(distinct_addresses.is_subset(&peers.iter().copied().collect()));
    assert_eq!(book.addresses_to_share(0, NOW, &mut draws(&[])), []);
}

/// The number drawn chooses among the addresses not yet taken, each with equal chance: of
/// three addresses, the numbers 0, 1 and 2 give one each.
#[test]
fn shared_address_is_the_one_the_number_chooses() {
    let (book, peers) = book_of(AddressPolicy::PrivateNetwork, 3);
    let chosen_addresses: BTreeSet<PeerAddress> = (0..3)
        .map(|number| {
            let [shared_address] = book.addresses_to_share(1, NOW, &mut draws(&[number]))[..]
            else {
                panic!("one address was asked for");
            };
            shared_address.address
        })
        .collect();
    assert_eq!(chosen_addresses, peers.iter().copied().collect());
}

#[test]
fn shares_the_stored_time_of_an_address() {
    let mut book = AddressBook::new(BookKey::new([7; 32]), AddressPolicy::PrivateNetwork);
    let peer = in_group(1, 0, 1);
    assert!(book.add(
        AddressReport {
            address: peer,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: HOUR_SECS
        },
        NOW,
        GRANTS
    ));
    assert_eq!(
        book.addresses_to_share(1_000, NOW, &mut draws(&[0])),
        [SeenAddress {
            address: peer,
            last_seen: NOW - DAY_SECS - HOUR_SECS
        }]
    );
}

/// An address of two new buckets and one of the tried table are each told once.
#[test]
fn shares_an_address_once_whatever_slots_it_holds() {
    let mut book = AddressBook::new(BookKey::new([7; 32]), AddressPolicy::PrivateNetwork);
    let new_peer = in_group(1, 0, 1);
    let tried_peer = in_group(2, 0, 1);
    assert!(book.add(
        AddressReport {
            address: new_peer,
            last_seen: NOW - DAY_SECS,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert!(book.add(
        AddressReport {
            address: new_peer,
            last_seen: NOW - DAY_SECS + 1,
            source: source(2),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert_eq!(new_slot_indexes(&book, new_peer).len(), 2);
    assert!(add_from(&mut book, tried_peer, source(1)));
    assert_eq!(book.mark_good(tried_peer, NOW), GoodOutcome::MovedToTried);
    let shared_addresses = book.addresses_to_share(1_000, NOW, &mut draws(&[0, 0]));
    assert_eq!(shared_addresses.len(), 2);
    assert_eq!(
        addresses_of(&shared_addresses),
        BTreeSet::from([new_peer, tried_peer])
    );
}

/// A terrible address is not told, and does not take the place of one that is.
#[test]
fn shares_no_terrible_address() {
    let (mut book, peers) = book_of(AddressPolicy::PrivateNetwork, 2);
    let terrible_peer = in_group(200, 0, 1);
    let stale_last_seen = NOW - HORIZON_SECS - 1;
    assert!(book.add(
        AddressReport {
            address: terrible_peer,
            last_seen: stale_last_seen,
            source: source(1),
            time_penalty_secs: 0
        },
        NOW,
        GRANTS
    ));
    assert!(entry(&book, terrible_peer).is_terrible(NOW));
    for seed in 0..20 {
        let shared_addresses = book.addresses_to_share(2, NOW, &mut random_numbers(seed));
        assert_eq!(shared_addresses.len(), 2);
        assert_eq!(
            addresses_of(&shared_addresses),
            peers.iter().copied().collect()
        );
    }
}

proptest! {
    /// Whatever the numbers drawn, a book with no terrible address tells as many addresses as
    /// its bounds allow, each one of its own and none twice.
    #[test]
    fn shared_addresses_are_distinct_addresses_of_the_book_within_the_bounds(
        num_addresses in 0_u8..60,
        max_addresses in 0_usize..20,
        seed in any::<u64>(),
    ) {
        let (book, peers) = book_of(AddressPolicy::Internet, num_addresses);
        let shared_addresses = book.addresses_to_share(max_addresses, NOW, &mut random_numbers(seed));
        let num_shared = max_addresses.min(usize::from(num_addresses) * 23 / 100);
        prop_assert_eq!(shared_addresses.len(), num_shared);
        let distinct_addresses = addresses_of(&shared_addresses);
        prop_assert_eq!(distinct_addresses.len(), num_shared);
        prop_assert!(distinct_addresses.is_subset(&peers.iter().copied().collect()));
        prop_assert!(shared_addresses.iter().all(|shared_address| shared_address.last_seen == NOW));
    }
    /// Whatever the key, the addresses one source group reports stay within 64 new buckets.
    #[test]
    fn one_source_group_reaches_at_most_64_new_buckets(key in any::<[u8; 32]>(), source_group in any::<u8>()) {
        let book = AddressBook::new(BookKey::new(key), AddressPolicy::Internet);
        let source_group = book.policy.group(source(source_group));
        let buckets: BTreeSet<usize> = (0..=255)
            .flat_map(|group| (1..=4).map(move |fourth| in_group(group, 0, fourth)))
            .map(|peer| book.new_slot_index(peer, source_group) / BUCKET_SLOTS)
            .collect();
        prop_assert!(buckets.len() <= usize::try_from(NEW_BUCKETS_PER_SOURCE_GROUP).unwrap());
        prop_assert!(buckets.iter().all(|bucket| *bucket < NUM_NEW_BUCKETS));
    }

    /// Whatever the key, the addresses of one group stay within 8 tried buckets.
    #[test]
    fn one_group_reaches_at_most_8_tried_buckets(key in any::<[u8; 32]>(), group in any::<u8>()) {
        let book = AddressBook::new(BookKey::new(key), AddressPolicy::Internet);
        let buckets: BTreeSet<usize> = (0..=255)
            .flat_map(|third| (1..=4).map(move |fourth| in_group(group, third, fourth)))
            .map(|peer| book.tried_slot_index(peer) / BUCKET_SLOTS)
            .collect();
        prop_assert!(buckets.len() <= usize::try_from(TRIED_BUCKETS_PER_GROUP).unwrap());
        prop_assert!(buckets.iter().all(|bucket| *bucket < NUM_TRIED_BUCKETS));
    }

    /// After any history the tables, the entries, the counts and the addresses that wait
    /// agree, and a selection gives an address of the table it was asked for.
    #[test]
    fn book_stays_consistent(key in any::<[u8; 32]>(), steps in proptest::collection::vec(step(), 1..300)) {
        let mut book = AddressBook::new(BookKey::new(key), AddressPolicy::Internet);
        let mut now = NOW;
        for (gap_secs, step) in steps {
            now += gap_secs;
            match step {
                Step::Add { peer: (group, fourth), source_group, age_secs, random } => {
                    book.add(AddressReport { address: in_group(group, 0, fourth), last_seen: now - age_secs, source: source(source_group), time_penalty_secs: 0 }, now, random);
                }
                Step::MarkGood { peer: (group, fourth) } => {
                    book.mark_good(in_group(group, 0, fourth), now);
                }
                Step::MarkAttempt { peer: (group, fourth), outcome } => {
                    book.mark_attempt(in_group(group, 0, fourth), outcome, now);
                }
                Step::ResolveCollisions => {
                    book.resolve_collisions(now);
                    assert_consistent(&book);
                }
                Step::Select { new_only, seed } => {
                    let from = if new_only { SelectFrom::NewTable } else { SelectFrom::EitherTable };
                    let selected = book.select(from, now, &mut random_numbers(seed));
                    let num_candidates = if new_only { book.num_new() } else { book.entries.len() };
                    prop_assert_eq!(selected.is_some(), num_candidates > 0);
                    if let Some(selected) = selected {
                        let placement = &entry(&book, selected).placement;
                        prop_assert!(!new_only || *placement != Placement::Tried);
                    }
                }
            }
        }
        assert_consistent(&book);
        assert_round_trips(&book);
    }
}

/// A book of `policy` that holds `num_addresses` addresses in the new table, each of a group
/// and from a source of its own and seen at `NOW`, and those addresses.
fn book_of(policy: AddressPolicy, num_addresses: u8) -> (AddressBook, Vec<PeerAddress>) {
    let mut book = AddressBook::new(BookKey::new([7; 32]), policy);
    let peers: Vec<PeerAddress> = (0..num_addresses)
        .map(|group| in_group(group, 0, 1))
        .collect();
    for (group, peer) in (0..num_addresses).zip(&peers) {
        assert!(add_from(&mut book, *peer, source(group)));
    }
    assert_eq!(book.num_new(), usize::from(num_addresses));
    (book, peers)
}

/// The addresses of `shared_addresses`, each once.
fn addresses_of(shared_addresses: &[SeenAddress]) -> BTreeSet<PeerAddress> {
    shared_addresses
        .iter()
        .map(|shared_address| shared_address.address)
        .collect()
}

#[test]
fn forwards_to_every_peer_when_they_are_at_most_two() {
    let book = book();
    let address = in_group(1, 0, 1);
    assert_eq!(
        book.peers_to_forward_to(address, NOW, []),
        Vec::<u64>::new()
    );
    assert_eq!(book.peers_to_forward_to(address, NOW, [5]), vec![5]);
    let mut both_peers = book.peers_to_forward_to(address, NOW, [5, 9]);
    both_peers.sort_unstable();
    assert_eq!(both_peers, vec![5, 9]);
}

#[test]
fn forwards_to_the_same_two_peers_in_whatever_order_they_are_given() {
    let book = book();
    let address = in_group(1, 0, 1);
    let chosen_peers = book.peers_to_forward_to(address, NOW, 0..20);
    assert_eq!(chosen_peers, vec![19, 18]);
    assert_eq!(
        book.peers_to_forward_to(address, NOW, (0..20).rev()),
        chosen_peers
    );
}

#[test]
fn forwards_another_address_to_other_peers() {
    let book = book();
    assert_eq!(
        book.peers_to_forward_to(in_group(1, 0, 2), NOW, 0..20),
        vec![6, 19]
    );
}

#[test]
fn book_of_another_key_forwards_to_other_peers() {
    let book = book_with_key(8);
    assert_eq!(
        book.peers_to_forward_to(in_group(1, 0, 1), NOW, 0..20),
        vec![17, 11]
    );
}

/// The choice changes at the second the address's day starts and at no other: the last
/// second before it gives the peers of the day before, and the day's last second its own.
#[test]
fn forwarding_choice_holds_for_the_day_of_the_address() {
    let book = book();
    let address = in_group(1, 0, 1);
    let today = book.forwarding_day(address, NOW);
    // The first second of the address's next day, which the book's key gives.
    let next_day_start = 1_800_013_467;
    assert!((NOW..NOW + DAY_SECS).contains(&next_day_start));
    assert_eq!(book.forwarding_day(address, next_day_start - 1), today);
    assert_eq!(book.forwarding_day(address, next_day_start), today + 1);
    assert_eq!(
        book.forwarding_day(address, next_day_start + DAY_SECS - 1),
        today + 1
    );
    assert_eq!(
        book.forwarding_day(address, next_day_start + DAY_SECS),
        today + 2
    );

    assert_eq!(
        book.peers_to_forward_to(address, next_day_start - 1, 0..20),
        vec![19, 18]
    );
    let next_day_peers = book.peers_to_forward_to(address, next_day_start, 0..20);
    assert_eq!(next_day_peers, vec![1, 17]);
    assert_eq!(
        book.peers_to_forward_to(address, next_day_start + DAY_SECS - 1, 0..20),
        next_day_peers
    );
}

#[test]
fn days_of_two_addresses_start_at_different_seconds() {
    let book = book();
    let day_starts: Vec<u64> = [in_group(1, 0, 1), in_group(1, 0, 2)]
        .into_iter()
        .map(|address| book.forwarding_day_start_secs(address))
        .collect();
    assert_eq!(day_starts, vec![42_267, 11_210]);
}

#[test]
fn forwarding_day_at_the_last_second_of_the_clock_does_not_overflow() {
    let book = book();
    let address = in_group(1, 0, 1);
    // The clock's last second is 25,215 seconds into its day, before the address's day starts.
    assert_eq!(book.forwarding_day(address, u64::MAX), u64::MAX / DAY_SECS);
}

#[test]
fn forwards_no_address_the_policy_refuses() {
    let book = book();
    assert_eq!(
        book.peers_to_forward_to(address("10.0.0.1:9000"), NOW, 0..20),
        Vec::<u64>::new()
    );
}

fn book_with_key(key_byte: u8) -> AddressBook {
    AddressBook::new(BookKey::new([key_byte; 32]), AddressPolicy::Internet)
}

fn book() -> AddressBook {
    book_with_key(7)
}

fn address(text: &str) -> PeerAddress {
    PeerAddress::new(text.parse().unwrap())
}

/// The routable IPv4 address `8.<group>.<third>.<fourth>`, in the group `8.<group>/16`.
fn in_group(group: u8, third: u8, fourth: u8) -> PeerAddress {
    PeerAddress::new(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(8, group, third, fourth)),
        9000,
    ))
}

/// A source in a group of its own, `9.<group>/16`.
fn source(group: u8) -> PeerAddress {
    PeerAddress::new(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(9, group, 0, 1)),
        9000,
    ))
}

fn entry(book: &AddressBook, address: PeerAddress) -> &Entry {
    book.entries.get(&address).unwrap()
}

fn new_slot_indexes(book: &AddressBook, address: PeerAddress) -> Vec<usize> {
    match &entry(book, address).placement {
        Placement::New { slot_indexes } => slot_indexes.clone(),
        Placement::Tried => panic!("{address:?} is in the tried table"),
    }
}

/// Adds `address` as seen now, reported by `source`, with no time penalty.
fn add_from(book: &mut AddressBook, address: PeerAddress, source: PeerAddress) -> bool {
    book.add(
        AddressReport {
            address,
            last_seen: NOW,
            source,
            time_penalty_secs: 0,
        },
        NOW,
        GRANTS,
    )
}

/// Two addresses of one group that one source reports into the same slot of the new table.
fn new_slot_collision(book: &AddressBook, source: PeerAddress) -> (PeerAddress, PeerAddress) {
    let source_group = book.policy.group(source);
    let mut by_slot = HashMap::new();
    for fourth in 1..=255 {
        let candidate = in_group(1, 0, fourth);
        let slot_index = book.new_slot_index(candidate, source_group);
        if let Some(first) = by_slot.insert(slot_index, candidate) {
            return (first, candidate);
        }
    }
    panic!(
        "255 addresses of one group from one source, which share a bucket of 64 slots, did not collide"
    );
}

/// The book of [`book_with_tried_collision`], its occupant and its newcomer, with a third
/// address in the slot of the new table that the occupant goes back to if it is evicted.
fn book_with_squatter() -> (AddressBook, PeerAddress, PeerAddress, PeerAddress) {
    let (mut book, occupant, newcomer) = book_with_tried_collision();
    let source_group = book.policy.group(source(1));
    let occupant_new_slot = book.new_slot_index(occupant, source_group);
    // An address of the occupant's group from the same source shares its bucket.
    let squatter = (0..=255)
        .flat_map(|third| (1..=255).map(move |fourth| in_group(1, third, fourth)))
        .filter(|candidate| ![occupant, newcomer].contains(candidate))
        .find(|candidate| book.new_slot_index(*candidate, source_group) == occupant_new_slot)
        .expect("65,280 addresses of one bucket of 64 slots hold one for a given slot");
    assert!(add_from(&mut book, squatter, source(1)));
    (book, occupant, newcomer, squatter)
}

/// Two addresses of one group with the same slot of the tried table.
fn tried_slot_collision(book: &AddressBook) -> (PeerAddress, PeerAddress) {
    let mut by_slot = HashMap::new();
    for third in 0..=255 {
        for fourth in 1..=255 {
            let candidate = in_group(1, third, fourth);
            if let Some(first) = by_slot.insert(book.tried_slot_index(candidate), candidate) {
                return (first, candidate);
            }
        }
    }
    panic!("65,280 addresses of one group, which has 512 tried slots, did not collide");
}

/// Every slot's address has an entry placed in that slot, every entry's slots hold its
/// address, and the counts are those of the entries.
fn assert_consistent(book: &AddressBook) {
    for (slot_index, slot) in book.new_slots.iter().enumerate() {
        if let Some(address) = slot {
            assert!(new_slot_indexes(book, *address).contains(&slot_index));
        }
    }
    for (slot_index, slot) in book.tried_slots.iter().enumerate() {
        if let Some(address) = slot {
            assert_eq!(entry(book, *address).placement, Placement::Tried);
            assert_eq!(book.tried_slot_index(*address), slot_index);
        }
    }
    let mut num_new = 0;
    let mut num_tried = 0;
    for (address, entry) in &book.entries {
        match &entry.placement {
            Placement::New { slot_indexes } => {
                num_new += 1;
                assert!((1..=MAX_NEW_BUCKETS_PER_ADDRESS).contains(&slot_indexes.len()));
                let buckets: BTreeSet<usize> = slot_indexes
                    .iter()
                    .map(|index| index / BUCKET_SLOTS)
                    .collect();
                assert_eq!(buckets.len(), slot_indexes.len(), "one slot a bucket");
                for slot_index in slot_indexes {
                    assert_eq!(book.new_slots[*slot_index], Some(*address));
                }
            }
            Placement::Tried => {
                num_tried += 1;
                assert_eq!(
                    book.tried_slots[book.tried_slot_index(*address)],
                    Some(*address)
                );
            }
        }
    }
    assert_eq!(book.num_tried(), num_tried);
    assert_eq!(book.num_new(), num_new);
    assert!(book.tried_collisions.len() <= MAX_TRIED_COLLISIONS);
    let waiting: BTreeSet<PeerAddress> = book.tried_collisions.iter().copied().collect();
    assert_eq!(
        waiting.len(),
        book.tried_collisions.len(),
        "each waits once"
    );
    for address in waiting {
        assert!(!new_slot_indexes(book, address).is_empty());
        assert!(entry(book, address).last_success.is_some());
    }
}

/// Random numbers given in order. Panics when asked for one more, which shows how many a
/// call takes.
fn draws(numbers: &[u64]) -> impl FnMut() -> u64 {
    let mut numbers = numbers.iter().copied();
    move || {
        numbers
            .next()
            .expect("the call drew more numbers than the test gave")
    }
}

/// A book with `occupant` in the tried table since `NOW` and `newcomer`, which answered at
/// `NOW + 1`, waiting for the occupant's slot. Their first sources are `source(1)` and
/// `source(2)`.
fn book_with_tried_collision() -> (AddressBook, PeerAddress, PeerAddress) {
    let mut book = book();
    let (occupant, newcomer) = tried_slot_collision(&book);
    assert!(add_from(&mut book, occupant, source(1)));
    assert!(add_from(&mut book, newcomer, source(2)));
    assert_eq!(book.mark_good(occupant, NOW), GoodOutcome::MovedToTried);
    assert_eq!(
        book.mark_good(newcomer, NOW + 1),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    (book, occupant, newcomer)
}

/// Asserts that `newcomer` took the tried slot and `occupant` went back to the new table.
fn assert_replaced(book: &AddressBook, occupant: PeerAddress, newcomer: PeerAddress) {
    assert_eq!(entry(book, newcomer).placement, Placement::Tried);
    assert_eq!(
        new_slot_indexes(book, occupant),
        [book.new_slot_index(occupant, book.policy.group(source(1)))]
    );
    assert_eq!((book.num_new(), book.num_tried()), (1, 1));
    assert_eq!(book.tried_collisions, []);
    assert_consistent(book);
}

/// Asserts that `newcomer` still waits for the slot `occupant` holds.
fn assert_waiting(book: &AddressBook, occupant: PeerAddress, newcomer: PeerAddress) {
    assert_eq!(entry(book, occupant).placement, Placement::Tried);
    assert_eq!(book.tried_collisions, [newcomer]);
    assert_consistent(book);
}

fn fresh_entry() -> Entry {
    Entry {
        source: source(1),
        last_seen: NOW,
        last_try: None,
        last_counted_attempt: None,
        last_success: None,
        num_attempts: 0,
        placement: Placement::Tried,
    }
}

/// One step of a random history of a book.
#[derive(Clone, Debug)]
enum Step {
    Add {
        peer: (u8, u8),
        source_group: u8,
        age_secs: u64,
        random: u64,
    },
    MarkGood {
        peer: (u8, u8),
    },
    MarkAttempt {
        peer: (u8, u8),
        outcome: AttemptOutcome,
    },
    ResolveCollisions,
    Select {
        new_only: bool,
        seed: u64,
    },
}

/// A step and the seconds that pass before it.
fn step() -> impl Strategy<Value = (u64, Step)> {
    // Few groups and many hosts, so that addresses meet in buckets and slots of both tables.
    let peer = (0..2u8, 1..=255u8);
    let step = prop_oneof![
        4 => (peer.clone(), 0..6u8, 0..40 * DAY_SECS, 0..4u64).prop_map(
            |(peer, source_group, age_secs, random)| Step::Add {
                peer,
                source_group,
                age_secs,
                random
            }
        ),
        4 => peer.clone().prop_map(|peer| Step::MarkGood { peer }),
        1 => (peer, any::<bool>()).prop_map(|(peer, failed)| Step::MarkAttempt {
            peer,
            outcome: if failed {
                AttemptOutcome::Failed
            } else {
                AttemptOutcome::Inconclusive
            },
        }),
        1 => Just(Step::ResolveCollisions),
        1 => (any::<bool>(), any::<u64>()).prop_map(|(new_only, seed)| Step::Select {
            new_only,
            seed
        }),
    ];
    (0..3 * HOUR_SECS, step)
}

/// A generator of random numbers from a seed (SplitMix64), for a selection in a test.
fn random_numbers(mut state: u64) -> impl FnMut() -> u64 {
    move || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }
}

/// What decoding the encoding of `book` gives, under the book's own policy.
fn reloaded(book: &AddressBook) -> Result<AddressBook, DecodeError> {
    AddressBook::decode(&book.encode(), book.policy)
}

/// The error of an encoding that is no book, for `reason`.
fn not_a_book(reason: &'static str) -> Option<DecodeError> {
    Some(DecodeError::Invalid {
        type_name: "AddressBook",
        reason,
    })
}

/// The entries of `book`, each with its new slots in ascending order, which is the order a
/// decoded book holds them in.
fn entries_with_sorted_slots(book: &AddressBook) -> BTreeMap<PeerAddress, Entry> {
    book.entries
        .iter()
        .map(|(address, entry)| {
            let mut entry = entry.clone();
            if let Placement::New { slot_indexes } = &mut entry.placement {
                slot_indexes.sort_unstable();
            }
            (*address, entry)
        })
        .collect()
}

/// Asserts that `book` decodes from its encoding to a book that holds the same and encodes
/// to the same bytes.
fn assert_round_trips(book: &AddressBook) {
    let encoded = book.encode();
    let decoded = AddressBook::decode(&encoded, book.policy)
        .unwrap_or_else(|error| panic!("the encoding of a book does not decode: {error:?}"));
    assert_consistent(&decoded);
    assert_eq!(
        entries_with_sorted_slots(&decoded),
        entries_with_sorted_slots(book)
    );
    assert_eq!(decoded.new_slots, book.new_slots);
    assert_eq!(decoded.tried_slots, book.tried_slots);
    assert_eq!(decoded.num_tried, book.num_tried);
    assert_eq!(decoded.last_good, book.last_good);
    assert_eq!(decoded.tried_collisions, book.tried_collisions);
    assert_eq!(*decoded.encode(), *encoded);
}

/// A book with an address in the tried table, one in the new table that waits for that
/// address's slot, and one in the new table that no connection was tried to, and those
/// addresses in that order.
fn stored_book() -> (AddressBook, [PeerAddress; 3]) {
    let mut book = book();
    let (occupant, waiting) = tried_slot_collision(&book);
    let untried = in_group(200, 0, 1);
    assert!(add_from(&mut book, occupant, source(1)));
    assert!(add_from(&mut book, waiting, source(2)));
    assert!(add_from(&mut book, untried, source(3)));
    assert_eq!(book.mark_good(occupant, NOW), GoodOutcome::MovedToTried);
    assert_eq!(
        book.mark_good(waiting, NOW + 1),
        GoodOutcome::TriedSlotTaken { occupant }
    );
    book.mark_attempt(untried, AttemptOutcome::Failed, NOW + 2);
    (book, [occupant, waiting, untried])
}

fn entry_mut(book: &mut AddressBook, address: PeerAddress) -> &mut Entry {
    book.entries.get_mut(&address).unwrap()
}

proptest! {
    /// Every other byte string is refused or decodes to a book that encodes to the same
    /// bytes: here the encoding of a book with one byte changed.
    #[test]
    fn book_with_a_changed_byte_is_refused_or_encodes_to_the_same_bytes(
        index in any::<prop::sample::Index>(),
        change in 1..=255_u8,
    ) {
        let (book, _) = stored_book();
        let mut encoded = book.encode().to_vec();
        let index = index.index(encoded.len());
        encoded[index] ^= change;
        if let Ok(decoded) = AddressBook::decode(&encoded, book.policy) {
            assert_consistent(&decoded);
            prop_assert_eq!(&*decoded.encode(), &encoded);
        }
    }
}

#[test]
fn empty_book_round_trips_as_its_key_and_three_empty_fields() {
    let book = book();
    assert_round_trips(&book);
    let mut expected = vec![7; 32];
    // No time an address answered, no addresses, none that waits.
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(*book.encode(), expected);
}

#[test]
fn encoding_of_a_book_fits_the_most_bytes_a_book_encodes_to() {
    // An address of each table at its longest: IPv6, from an IPv6 source, with every time
    // known, and for the new one a slot in each of eight buckets.
    let mut book = book();
    let v6 = |last: u16| address(&format!("[2001:db8:{last:x}::1]:9000"));
    for (index, peer) in [v6(1), v6(2)].into_iter().enumerate() {
        let slot_indexes = (0..8)
            .map(|bucket| book.slot_index(NEW_SLOT_TAG, bucket, peer))
            .collect();
        book.entries.insert(
            peer,
            Entry {
                source: v6(3),
                last_seen: NOW,
                last_try: Some(NOW),
                last_counted_attempt: Some(NOW),
                last_success: Some(NOW),
                num_attempts: 1,
                placement: if index == 0 {
                    Placement::New { slot_indexes }
                } else {
                    Placement::Tried
                },
            },
        );
    }
    book.last_good = Some(NOW);
    let frame_bytes = 32 + 9 + 4 + 4;
    let new_entry_bytes = 2 * 19 + 8 + 3 * 9 + 4 + 1 + 4 + 4 * 8;
    let tried_entry_bytes = 2 * 19 + 8 + 3 * 9 + 4 + 1;
    assert_eq!(
        book.encode().len(),
        frame_bytes + new_entry_bytes + tried_entry_bytes
    );
    // Ten addresses that wait, and every slot of both tables holding the longest entry.
    assert_eq!(
        AddressBook::MAX_ENCODED_BYTES,
        frame_bytes + 10 * 19 + (1_024 + 256) * 64 * new_entry_bytes
    );
}

#[test]
fn book_with_both_tables_and_a_waiting_address_round_trips() {
    let (book, [_, waiting, _]) = stored_book();
    assert_eq!(book.tried_collisions, [waiting]);
    assert_eq!((book.num_new(), book.num_tried()), (2, 1));
    assert_round_trips(&book);
}

#[test]
fn decoded_book_places_a_new_report_as_the_book_it_was_encoded_from() {
    let (mut book, _) = stored_book();
    let mut decoded = reloaded(&book).unwrap();
    let (peer, peer_source) = (in_group(77, 0, 1), source(77));
    assert!(add_from(&mut book, peer, peer_source));
    assert!(add_from(&mut decoded, peer, peer_source));
    assert_eq!(
        new_slot_indexes(&decoded, peer),
        new_slot_indexes(&book, peer)
    );
}

#[test]
fn rejects_every_truncation_of_a_book_and_a_byte_after_it() {
    let (book, _) = stored_book();
    let encoded = book.encode();
    for len in 0..encoded.len() {
        assert!(
            AddressBook::decode(&encoded[..len], book.policy).is_err(),
            "the first {len} bytes decoded"
        );
    }
    let mut with_trailing_byte = encoded.to_vec();
    with_trailing_byte.push(0);
    assert_eq!(
        AddressBook::decode(&with_trailing_byte, book.policy).err(),
        Some(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn rejects_addresses_that_do_not_ascend() {
    // The key, no time an address answered and the count, then two entries of one length:
    // two IPv4 addresses, a time, three absent times, the attempts, the table and one slot.
    const ENTRIES_START: usize = 32 + 1 + 4;
    const ENTRY_BYTES: usize = 2 * 7 + 8 + 3 + 4 + 1 + 4 + 4;
    let mut book = book();
    let (lower, higher) = (in_group(1, 0, 1), in_group(2, 0, 1));
    assert!(lower < higher);
    assert!(add_from(&mut book, lower, source(1)));
    assert!(add_from(&mut book, higher, source(2)));
    let encoded = book.encode();
    assert_eq!(encoded.len(), ENTRIES_START + 2 * ENTRY_BYTES + 4);
    let (first, second) = encoded[ENTRIES_START..][..2 * ENTRY_BYTES].split_at(ENTRY_BYTES);
    let mut swapped = encoded[..ENTRIES_START].to_vec();
    swapped.extend_from_slice(second);
    swapped.extend_from_slice(first);
    swapped.extend_from_slice(&encoded[ENTRIES_START + 2 * ENTRY_BYTES..]);
    assert_eq!(
        AddressBook::decode(&swapped, book.policy).err(),
        not_a_book("the addresses do not ascend")
    );

    // The same address twice does not ascend either.
    let mut repeated = encoded[..ENTRIES_START].to_vec();
    repeated.extend_from_slice(first);
    repeated.extend_from_slice(first);
    repeated.extend_from_slice(&encoded[ENTRIES_START + 2 * ENTRY_BYTES..]);
    assert_eq!(
        AddressBook::decode(&repeated, book.policy).err(),
        not_a_book("the addresses do not ascend")
    );
}

#[test]
fn rejects_an_address_the_policy_refuses() {
    let mut book = AddressBook::new(BookKey::new([7; 32]), AddressPolicy::PrivateNetwork);
    assert!(add_from(&mut book, address("127.0.0.1:9000"), source(1)));
    // An IPv6 address, which answered.
    let v6 = address("[2001:db8::1]:9000");
    assert!(add_from(&mut book, v6, address("[2001:db8::2]:9000")));
    assert_eq!(book.mark_good(v6, NOW), GoodOutcome::MovedToTried);
    assert_round_trips(&book);
    assert_eq!(
        AddressBook::decode(&book.encode(), AddressPolicy::Internet).err(),
        not_a_book("an address the policy refuses")
    );
}

#[test]
fn accepts_the_most_attempts_a_book_stores_and_rejects_one_more() {
    let (mut book, [_, _, untried]) = stored_book();
    entry_mut(&mut book, untried).num_attempts = MAX_STORED_ATTEMPTS;
    assert_round_trips(&book);
    entry_mut(&mut book, untried).num_attempts = MAX_STORED_ATTEMPTS + 1;
    assert_eq!(
        reloaded(&book).err(),
        not_a_book("more attempts than a book counts")
    );
}

/// Breaks what a book knows of an address.
type BreakEntry = fn(&mut AddressBook, PeerAddress);

#[test]
fn rejects_what_a_book_knows_of_an_address_that_does_not_agree_with_itself() {
    let never_tried = "an address that answered or failed was never tried";
    // The address that waits answered, and the untried one failed once.
    let (book, [_, waiting, untried]) = stored_book();
    assert_eq!(entry(&book, untried).num_attempts, 1);
    let break_book: [(BreakEntry, PeerAddress, &str); 4] = [
        (
            |book, address| entry_mut(book, address).last_try = None,
            waiting,
            never_tried,
        ),
        (
            |book, address| entry_mut(book, address).last_try = None,
            untried,
            never_tried,
        ),
        (
            |book, address| entry_mut(book, address).last_counted_attempt = None,
            untried,
            "counted attempts without the time of the last",
        ),
        (
            |book, _| book.last_good = None,
            waiting,
            "an address answered and the book has no time one did",
        ),
    ];
    for (break_it, address, reason) in break_book {
        let (mut book, _) = stored_book();
        break_it(&mut book, address);
        assert_eq!(reloaded(&book).err(), not_a_book(reason));
    }
}

#[test]
fn rejects_more_addresses_than_a_book_has_slots() {
    let mut encoded = book().encode().to_vec();
    // The count of addresses follows the key and the absent time an address answered.
    assert_eq!(encoded[33..37], [0; 4]);
    encoded[33..37].copy_from_slice(&81_921_u32.to_le_bytes());
    assert_eq!(
        AddressBook::decode(&encoded, AddressPolicy::Internet).err(),
        Some(DecodeError::LengthOverCap {
            type_name: "AddressBook.entries",
            len: 81_921,
            cap: 81_920
        })
    );
}

/// The slots of an address are written in ascending order. Two that are each the slot of
/// the address in its bucket, written the other way round, are no book's encoding.
#[test]
fn rejects_the_slots_of_an_address_in_descending_order() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    let [first_slot] = new_slot_indexes(&book, peer)[..] else {
        panic!("not one slot");
    };
    // A slot of the address in another bucket, above the first.
    let second_bucket = first_slot / BUCKET_SLOTS + 1;
    let second_slot = book.slot_index(NEW_SLOT_TAG, u64::try_from(second_bucket).unwrap(), peer);
    entry_mut(&mut book, peer).placement = Placement::New {
        slot_indexes: vec![first_slot, second_slot],
    };
    book.new_slots[second_slot] = Some(peer);
    assert_round_trips(&book);

    let mut encoded = book.encode().to_vec();
    // The two slots are the last bytes before the count of the addresses that wait.
    let slots_start = encoded.len() - 4 - 8;
    let (first_bytes, second_bytes) = (
        u32::try_from(first_slot).unwrap().to_le_bytes(),
        u32::try_from(second_slot).unwrap().to_le_bytes(),
    );
    assert_eq!(encoded[slots_start..][..4], first_bytes);
    encoded[slots_start..][..4].copy_from_slice(&second_bytes);
    encoded[slots_start + 4..][..4].copy_from_slice(&first_bytes);
    assert_eq!(
        AddressBook::decode(&encoded, book.policy).err(),
        not_a_book("the buckets of an address do not ascend")
    );
}

#[test]
fn rejects_a_tried_address_that_never_answered() {
    let (mut book, [occupant, _, _]) = stored_book();
    entry_mut(&mut book, occupant).last_success = None;
    assert_eq!(
        reloaded(&book).err(),
        not_a_book("a tried address that never answered")
    );
}

#[test]
fn rejects_two_addresses_in_one_tried_slot() {
    let (mut book, [_, waiting, _]) = stored_book();
    book.tried_collisions.clear();
    entry_mut(&mut book, waiting).placement = Placement::Tried;
    assert_eq!(
        reloaded(&book).err(),
        not_a_book("two addresses in one tried slot")
    );
}

#[test]
fn rejects_an_unknown_table() {
    let mut book = book();
    let peer = in_group(1, 0, 1);
    assert!(add_from(&mut book, peer, source(1)));
    assert_eq!(book.mark_good(peer, NOW), GoodOutcome::MovedToTried);
    let mut encoded = book.encode().to_vec();
    // The table of the one address is the last byte before the count of those that wait.
    let table_index = encoded.len() - 4 - 1;
    assert_eq!(encoded[table_index], 0);
    encoded[table_index] = 2;
    assert_eq!(
        AddressBook::decode(&encoded, book.policy).err(),
        Some(DecodeError::UnknownTag {
            type_name: "AddressBook.table",
            tag: 2
        })
    );
}

#[test]
fn rejects_a_new_address_with_no_slot_or_more_than_eight() {
    let (mut book, [_, _, untried]) = stored_book();
    let [slot_index] = new_slot_indexes(&book, untried)[..] else {
        panic!("not one slot");
    };
    entry_mut(&mut book, untried).placement = Placement::New {
        slot_indexes: vec![],
    };
    assert_eq!(
        reloaded(&book).err(),
        Some(DecodeError::Empty {
            type_name: "AddressBook.new_slots"
        })
    );
    entry_mut(&mut book, untried).placement = Placement::New {
        slot_indexes: vec![slot_index; MAX_NEW_BUCKETS_PER_ADDRESS + 1],
    };
    assert_eq!(
        reloaded(&book).err(),
        Some(DecodeError::LengthOverCap {
            type_name: "AddressBook.new_slots",
            len: 9,
            cap: 8
        })
    );
}

#[test]
fn rejects_a_new_slot_that_is_not_the_one_of_the_address() {
    let (book, [_, _, untried]) = stored_book();
    let [slot_index] = new_slot_indexes(&book, untried)[..] else {
        panic!("not one slot");
    };
    // Another slot of the same bucket.
    let other_in_bucket = slot_index ^ 1;
    let cases = [
        (vec![book.new_slots.len()], "a slot past the new table"),
        (
            vec![other_in_bucket],
            "not the slot of the address in its bucket",
        ),
        (
            vec![slot_index, slot_index],
            "the buckets of an address do not ascend",
        ),
    ];
    for (slot_indexes, reason) in cases {
        let (mut book, _) = stored_book();
        entry_mut(&mut book, untried).placement = Placement::New { slot_indexes };
        assert_eq!(reloaded(&book).err(), not_a_book(reason));
    }
}

#[test]
fn rejects_two_addresses_in_one_new_slot() {
    let mut book = book();
    // Two addresses that the key gives the same slot of the first bucket.
    let slot_in_first_bucket =
        |book: &AddressBook, fourth: u8| book.slot_index(NEW_SLOT_TAG, 0, in_group(1, 0, fourth));
    let (first, second) = (1..=255_u8)
        .flat_map(|first| (first + 1..=255).map(move |second| (first, second)))
        .find(|(first, second)| {
            slot_in_first_bucket(&book, *first) == slot_in_first_bucket(&book, *second)
        })
        .expect("of 255 addresses two share one of 64 slots");
    for fourth in [first, second] {
        book.entries.insert(
            in_group(1, 0, fourth),
            Entry {
                source: source(1),
                last_seen: NOW,
                last_try: None,
                last_counted_attempt: None,
                last_success: None,
                num_attempts: 0,
                placement: Placement::New {
                    slot_indexes: vec![slot_in_first_bucket(&book, fourth)],
                },
            },
        );
    }
    assert_eq!(
        reloaded(&book).err(),
        not_a_book("two addresses in one new slot")
    );
}

#[test]
fn rejects_an_address_that_must_not_wait_for_a_tried_slot() {
    let (_, [occupant, waiting, untried]) = stored_book();
    let not_in_the_book = in_group(99, 0, 1);
    let not_new_and_answered =
        "an address that waits for a tried slot is not in the new table or never answered";
    let cases = [
        (vec![not_in_the_book], not_new_and_answered),
        (vec![occupant], not_new_and_answered),
        (vec![untried], not_new_and_answered),
        (
            vec![waiting, waiting],
            "an address waits twice for a tried slot",
        ),
    ];
    for (tried_collisions, reason) in cases {
        let (mut book, _) = stored_book();
        book.tried_collisions = tried_collisions;
        assert_eq!(reloaded(&book).err(), not_a_book(reason));
    }

    // An address whose tried slot is free does not wait for it.
    let mut free_slot_book = book();
    assert!(add_from(&mut free_slot_book, waiting, source(2)));
    entry_mut(&mut free_slot_book, waiting).last_success = Some(NOW);
    entry_mut(&mut free_slot_book, waiting).last_try = Some(NOW);
    free_slot_book.last_good = Some(NOW);
    free_slot_book.tried_collisions = vec![waiting];
    assert_eq!(
        reloaded(&free_slot_book).err(),
        not_a_book("an address waits for a tried slot that is free")
    );

    // More wait than a book lets.
    let (mut crowded_book, _) = stored_book();
    crowded_book.tried_collisions = vec![waiting; MAX_TRIED_COLLISIONS + 1];
    assert_eq!(
        reloaded(&crowded_book).err(),
        Some(DecodeError::LengthOverCap {
            type_name: "AddressBook.tried_collisions",
            len: 11,
            cap: 10
        })
    );
}

#[test]
fn address_was_tried_recently_for_ten_minutes_after_an_attempt_or_an_answer() {
    let mut book = book();
    let (failed, answered, unknown) = (in_group(1, 0, 1), in_group(2, 0, 1), in_group(3, 0, 1));
    assert!(add_from(&mut book, failed, source(1)));
    assert!(add_from(&mut book, answered, source(1)));
    assert!(!book.was_tried_recently(failed, NOW));

    book.mark_attempt(failed, AttemptOutcome::Failed, NOW);
    assert_eq!(book.mark_good(answered, NOW), GoodOutcome::MovedToTried);
    for address in [failed, answered] {
        assert!(book.was_tried_recently(address, NOW));
        assert!(book.was_tried_recently(address, NOW + 10 * 60 - 1));
        assert!(!book.was_tried_recently(address, NOW + 10 * 60));
    }
    assert!(!book.was_tried_recently(unknown, NOW));
}

/// The place of a group is the hash of the key and the group alone, so the same for every
/// address of the group.
#[test]
fn group_place_is_the_keyed_hash_of_the_group_of_an_address() {
    let book = AddressBook::new(BookKey::new([7; 32]), AddressPolicy::Internet);
    let place_of = |group: u8| {
        let mut preimage = vec![7; 32];
        AddressPolicy::Internet
            .group(in_group(group, 0, 1))
            .encode_to(&mut preimage);
        let digest = LedgerHasher::hash(GROUP_PLACE_TAG, &preimage);
        u64::from_le_bytes(digest.0[..8].try_into().unwrap())
    };

    assert_eq!(book.group_place(in_group(1, 0, 1)), place_of(1));
    assert_eq!(book.group_place(in_group(1, 200, 9)), place_of(1));
    assert_eq!(book.group_place(in_group(2, 0, 1)), place_of(2));
}
