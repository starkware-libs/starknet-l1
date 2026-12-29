use std::time::{Duration, Instant};

use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::units::PeerId;

use crate::stale_tip_watch::{ExtraOutboundCandidate, StaleTipWatch, least_useful_outbound};

const STALE_AFTER: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(600);

/// A block hash that differs from another by `byte`.
fn tip(byte: u8) -> BlockHash {
    BlockHash::from([byte; 32])
}

/// A watch started at `start` on `tip(1)`, whose first check is due at once.
fn watch(start: Instant) -> StaleTipWatch {
    StaleTipWatch::new(tip(1), start, start)
}

#[test]
fn tip_is_stale_only_once_it_is_older_than_the_time_given() {
    let start = Instant::now();
    assert_eq!(
        watch(start).check_when_due(start + STALE_AFTER, STALE_AFTER, CHECK_INTERVAL, false),
        Some(false)
    );
    assert_eq!(
        watch(start).check_when_due(
            start + STALE_AFTER + Duration::from_nanos(1),
            STALE_AFTER,
            CHECK_INTERVAL,
            false
        ),
        Some(true)
    );
}

#[test]
fn old_tip_is_not_stale_while_a_header_backs_a_sync() {
    let start = Instant::now();
    let long_after = start + 10 * STALE_AFTER;
    assert_eq!(
        watch(start).check_when_due(long_after, STALE_AFTER, CHECK_INTERVAL, true),
        Some(false)
    );
}

#[test]
fn tip_that_changed_is_as_old_as_the_change_and_one_seen_again_is_not_renewed() {
    let start = Instant::now();
    let changed_at = start + STALE_AFTER;
    let mut watch = watch(start);
    watch.observe(tip(2), changed_at);
    // The same tip, seen later, is as old as when it was first seen.
    watch.observe(tip(2), changed_at + Duration::from_secs(10));

    let mut at_the_age = watch;
    assert_eq!(
        at_the_age.check_when_due(changed_at + STALE_AFTER, STALE_AFTER, CHECK_INTERVAL, false),
        Some(false)
    );
    assert_eq!(
        watch.check_when_due(
            changed_at + STALE_AFTER + Duration::from_nanos(1),
            STALE_AFTER,
            CHECK_INTERVAL,
            false
        ),
        Some(true)
    );
}

#[test]
fn checks_are_one_check_interval_apart() {
    let start = Instant::now();
    let mut watch = StaleTipWatch::new(tip(1), start, start + CHECK_INTERVAL);
    let before_the_first = start + CHECK_INTERVAL - Duration::from_nanos(1);
    assert_eq!(
        watch.check_when_due(before_the_first, STALE_AFTER, CHECK_INTERVAL, false),
        None
    );
    let first = start + CHECK_INTERVAL;
    assert_eq!(
        watch.check_when_due(first, STALE_AFTER, CHECK_INTERVAL, false),
        Some(true)
    );
    let before_the_second = first + CHECK_INTERVAL - Duration::from_nanos(1);
    assert_eq!(
        watch.check_when_due(before_the_second, STALE_AFTER, CHECK_INTERVAL, false),
        None
    );
    assert_eq!(
        watch.check_when_due(first + CHECK_INTERVAL, STALE_AFTER, CHECK_INTERVAL, false),
        Some(true)
    );
}

fn candidate(peer: u64, last_novel_block: Option<Instant>) -> ExtraOutboundCandidate {
    ExtraOutboundCandidate {
        peer: PeerId(peer),
        last_novel_block,
    }
}

#[test]
fn no_candidates_give_no_connection_to_close() {
    assert_eq!(least_useful_outbound(&[]), None);
}

#[test]
fn of_peers_that_brought_no_block_the_one_connected_last_is_closed() {
    let candidates = [candidate(3, None), candidate(7, None), candidate(5, None)];
    assert_eq!(least_useful_outbound(&candidates), Some(PeerId(7)));
}

#[test]
fn peer_that_brought_no_block_is_closed_before_any_that_did() {
    let start = Instant::now();
    let candidates = [
        candidate(3, None),
        candidate(7, Some(start)),
        candidate(5, Some(start + Duration::from_secs(1))),
    ];
    assert_eq!(least_useful_outbound(&candidates), Some(PeerId(3)));
}

#[test]
fn of_peers_that_brought_blocks_the_one_whose_last_is_oldest_is_closed() {
    let start = Instant::now();
    let candidates = [
        candidate(3, Some(start + Duration::from_secs(2))),
        candidate(7, Some(start + Duration::from_secs(1))),
        candidate(5, Some(start + Duration::from_secs(3))),
    ];
    assert_eq!(least_useful_outbound(&candidates), Some(PeerId(7)));
}

#[test]
fn of_peers_whose_last_block_came_at_one_time_the_one_connected_last_is_closed() {
    let start = Instant::now();
    let candidates = [candidate(3, Some(start)), candidate(7, Some(start))];
    assert_eq!(least_useful_outbound(&candidates), Some(PeerId(7)));
}
