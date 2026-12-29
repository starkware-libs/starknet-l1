use std::net::SocketAddr;

use super::*;

#[test]
fn dialed_peer_is_asked_once_and_never_answered() {
    let mut exchange = AddressExchange::new(Direction::Outbound, Instant::now());
    assert!(exchange.take_question());
    assert!(!exchange.take_question());
    assert!(!exchange.take_answer());
}

#[test]
fn exchange_without_addresses_asks_answers_takes_and_forwards_nothing() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::without_addresses(connected_at);
    assert!(!exchange.take_question());
    assert!(!exchange.take_answer());
    // Also once an allowance would have grown, and after the peer told an address.
    let later = connected_at + Duration::from_secs(3_600);
    assert_eq!(exchange.take_addresses(3, later), 0);
    let told = SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([10, 0, 0, 1], 9000))),
        last_seen: 0,
    };
    assert!(!exchange.note_addresses_told(&[told]));
    assert!(!exchange.is_forwarded_to());
    assert!(!exchange.is_announcement_due(later));
}

#[test]
fn peer_that_dialed_is_answered_once_and_never_asked() {
    let mut exchange = AddressExchange::new(Direction::Inbound, Instant::now());
    assert!(exchange.take_answer());
    assert!(!exchange.take_answer());
    assert!(!exchange.take_question());
}

#[test]
fn peer_that_was_not_asked_may_tell_one_address() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    assert_eq!(exchange.take_addresses(3, connected_at), 1);
    assert_eq!(exchange.take_addresses(3, connected_at), 0);
}

#[test]
fn asked_peer_may_answer_with_the_most_addresses_and_one() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, connected_at);
    assert!(exchange.take_question());
    assert_eq!(
        exchange.take_addresses(MAX_ADDRESSES_PER_MESSAGE, connected_at),
        MAX_ADDRESSES_PER_MESSAGE
    );
    assert_eq!(exchange.take_addresses(2, connected_at), 1);
    assert_eq!(exchange.take_addresses(2, connected_at), 0);
}

#[test]
fn allowance_grows_by_an_address_each_interval() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    assert_eq!(exchange.take_addresses(1, connected_at), 1);
    let just_short = connected_at + ADDRESS_ALLOWANCE_INTERVAL - Duration::from_millis(1);
    assert_eq!(exchange.take_addresses(1, just_short), 0);
    assert_eq!(
        exchange.take_addresses(1, connected_at + ADDRESS_ALLOWANCE_INTERVAL),
        1
    );
    assert_eq!(
        exchange.take_addresses(5, connected_at + 4 * ADDRESS_ALLOWANCE_INTERVAL),
        3
    );
}

/// A call within an interval does not start the interval over.
#[test]
fn part_of_an_interval_counts_toward_the_next_address() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    assert_eq!(exchange.take_addresses(1, connected_at), 1);
    for millis in [3_000, 6_000, 9_999] {
        assert_eq!(
            exchange.take_addresses(1, connected_at + Duration::from_millis(millis)),
            0
        );
    }
    assert_eq!(
        exchange.take_addresses(1, connected_at + Duration::from_millis(10_000)),
        1
    );
}

/// An address taken half way through an interval leaves that half counted: the next address
/// is allowed at the end of the interval, not a whole interval after the one taken.
#[test]
fn part_of_an_interval_is_kept_when_an_address_is_taken_within_it() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    let after = |millis| connected_at + Duration::from_millis(millis);
    assert_eq!(exchange.take_addresses(1, connected_at), 1);
    assert_eq!(exchange.take_addresses(1, after(15_000)), 1);
    assert_eq!(exchange.take_addresses(1, after(19_999)), 0);
    assert_eq!(exchange.take_addresses(1, after(20_000)), 1);
}

#[test]
fn allowance_stops_growing_at_the_most_addresses_of_a_message() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    let much_later = connected_at + 5_000 * ADDRESS_ALLOWANCE_INTERVAL;
    assert_eq!(
        exchange.take_addresses(MAX_ADDRESS_ALLOWANCE + 1, much_later),
        MAX_ADDRESS_ALLOWANCE
    );
    assert_eq!(exchange.take_addresses(1, much_later), 0);
}

/// The allowance of an asked peer is over the cap until it answers: time adds nothing to it
/// and takes nothing from it.
#[test]
fn time_leaves_an_allowance_over_the_cap_as_it_is() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, connected_at);
    assert!(exchange.take_question());
    let later = connected_at + 7 * ADDRESS_ALLOWANCE_INTERVAL;
    assert_eq!(
        exchange.take_addresses(MAX_ADDRESSES_PER_MESSAGE + 5, later),
        MAX_ADDRESSES_PER_MESSAGE + 1
    );
}

#[test]
fn clock_that_reads_earlier_adds_nothing() {
    let connected_at = Instant::now() + Duration::from_secs(60);
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    assert_eq!(
        exchange.take_addresses(2, connected_at - Duration::from_secs(60)),
        1
    );
    assert_eq!(
        exchange.take_addresses(2, connected_at + ADDRESS_ALLOWANCE_INTERVAL),
        1
    );
}

#[test]
fn dialed_peer_is_forwarded_addresses_from_the_start() {
    let exchange = AddressExchange::new(Direction::Outbound, Instant::now());
    assert!(exchange.is_forwarded_to());
}

#[test]
fn peer_that_dialed_is_forwarded_addresses_once_it_asks_or_tells() {
    let mut asking = AddressExchange::new(Direction::Inbound, Instant::now());
    assert!(!asking.is_forwarded_to());
    assert!(asking.take_answer());
    assert!(asking.is_forwarded_to());

    let mut telling = AddressExchange::new(Direction::Inbound, Instant::now());
    assert!(telling.note_addresses_told(&told(0)));
    assert!(telling.is_forwarded_to());
}

#[test]
fn peer_that_is_forwarded_nothing_queues_nothing() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, now);
    exchange.queue_to_forward(seen(1), 0);
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), vec![]);
}

#[test]
fn message_of_ten_addresses_is_news_and_one_of_eleven_is_not() {
    let mut exchange = AddressExchange::new(Direction::Inbound, Instant::now());
    assert!(exchange.note_addresses_told(&told(MAX_NEWS_ADDRESSES_PER_MESSAGE)));
    assert!(!exchange.note_addresses_told(&told(MAX_NEWS_ADDRESSES_PER_MESSAGE + 1)));
}

#[test]
fn answer_to_the_question_is_no_news_and_the_message_after_it_is() {
    let mut exchange = AddressExchange::new(Direction::Outbound, Instant::now());
    assert!(exchange.take_question());
    assert!(!exchange.note_addresses_told(&told(1)));
    assert!(exchange.note_addresses_told(&told(1)));
}

#[test]
fn answer_of_the_most_addresses_may_be_followed_by_more_of_it() {
    let mut exchange = AddressExchange::new(Direction::Outbound, Instant::now());
    assert!(exchange.take_question());
    assert!(!exchange.note_addresses_told(&told(MAX_ADDRESSES_PER_MESSAGE)));
    // Short enough to be news, were it not the rest of the answer.
    assert!(!exchange.note_addresses_told(&told(1)));
    assert!(exchange.note_addresses_told(&told(1)));
}

#[test]
fn queued_addresses_wait_for_the_peers_time_and_go_in_order() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, connected_at);
    assert!(exchange.is_forward_due(connected_at));
    assert_eq!(
        exchange.take_addresses_to_forward(connected_at, DELAY),
        vec![]
    );

    exchange.queue_to_forward(seen(1), 0);
    exchange.queue_to_forward(seen(2), 0);
    let before_due = connected_at + DELAY - Duration::from_nanos(1);
    assert!(!exchange.is_forward_due(before_due));
    let due_at = connected_at + DELAY;
    assert!(exchange.is_forward_due(due_at));
    assert_eq!(
        exchange.take_addresses_to_forward(due_at, DELAY),
        vec![seen(1), seen(2)]
    );
    assert!(!exchange.is_forward_due(due_at));
    assert_eq!(
        exchange.take_addresses_to_forward(due_at + DELAY, DELAY),
        vec![]
    );
}

#[test]
fn address_is_forwarded_to_a_peer_once() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, now);
    exchange.queue_to_forward(seen(1), 0);
    // The same address with a later time and then an earlier one, queued before the first
    // is sent: it goes once, with the latest of the times.
    let later = SeenAddress {
        last_seen: 8,
        ..seen(1)
    };
    let earlier = SeenAddress {
        last_seen: 6,
        ..seen(1)
    };
    exchange.queue_to_forward(later, 0);
    exchange.queue_to_forward(earlier, 0);
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), vec![later]);
    exchange.queue_to_forward(seen(1), 0);
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), vec![]);
}

#[test]
fn address_the_peer_told_or_was_answered_is_not_forwarded_to_it() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, now);
    assert!(exchange.note_addresses_told(&[seen(1)]));
    exchange.note_addresses_answered(&[seen(2)]);
    for host in 1..=3 {
        exchange.queue_to_forward(seen(host), 0);
    }
    assert_eq!(
        exchange.take_addresses_to_forward(now, DELAY),
        vec![seen(3)]
    );
}

#[test]
fn full_queue_gives_the_place_the_random_number_chooses() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, now);
    let num_queued = u16::try_from(MAX_ADDRESSES_PER_MESSAGE).unwrap();
    for host in 0..num_queued {
        exchange.queue_to_forward(seen(host), 0);
    }
    // 1,007 is 7 past the queue's length of 1,000.
    exchange.queue_to_forward(seen(num_queued), 1_007);
    let mut expected: Vec<SeenAddress> = (0..num_queued).map(seen).collect();
    expected[7] = seen(num_queued);
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), expected);
}

#[test]
fn address_queued_already_takes_no_place_in_a_full_queue() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, now);
    let num_queued = u16::try_from(MAX_ADDRESSES_PER_MESSAGE).unwrap();
    for host in 0..num_queued {
        exchange.queue_to_forward(seen(host), 0);
    }
    // Queued a second time, the first address would take the eighth's place.
    exchange.queue_to_forward(seen(0), 7);
    let expected: Vec<SeenAddress> = (0..num_queued).map(seen).collect();
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), expected);
}

/// The peer told the node the second queued address after it was queued, and that address is
/// the oldest the full set of known ones holds: recording the first as known forgets it, and
/// it is still not forwarded.
#[test]
fn queued_address_the_peer_told_since_is_not_forwarded_when_the_known_ones_are_full() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, now);
    assert!(exchange.note_addresses_told(&[]));
    exchange.queue_to_forward(seen(1), 0);
    exchange.queue_to_forward(seen(2), 0);
    exchange.note_addresses_told(&[seen(2)]);
    let others: Vec<SeenAddress> = (10..).take(MAX_KNOWN_ADDRESSES - 1).map(seen).collect();
    exchange.note_addresses_answered(&others);
    assert_eq!(
        exchange.take_addresses_to_forward(now, DELAY),
        vec![seen(1)]
    );
}

#[test]
fn known_addresses_forget_the_oldest_past_their_cap() {
    let mut known_addresses = KnownAddresses::default();
    let num_known = u16::try_from(MAX_KNOWN_ADDRESSES).unwrap();
    for host in 0..num_known {
        assert!(known_addresses.insert(seen(host).address));
    }
    assert!(!known_addresses.insert(seen(0).address));
    assert!(known_addresses.contains(seen(0).address));

    assert!(known_addresses.insert(seen(num_known).address));
    assert!(!known_addresses.contains(seen(0).address));
    assert!(known_addresses.contains(seen(1).address));
    assert!(known_addresses.contains(seen(num_known).address));
    assert_eq!(known_addresses.addresses.len(), MAX_KNOWN_ADDRESSES);
    assert_eq!(known_addresses.oldest_first.len(), MAX_KNOWN_ADDRESSES);
}

#[test]
fn address_is_fresh_within_ten_minutes_before_and_up_to_ten_ahead() {
    const NOW: u64 = 1_800_000_000;
    let window = FORWARDED_ADDRESS_WINDOW_SECS;
    assert!(is_fresh_to_forward(NOW, NOW));
    assert!(is_fresh_to_forward(NOW - window + 1, NOW));
    assert!(!is_fresh_to_forward(NOW - window, NOW));
    assert!(is_fresh_to_forward(NOW + window, NOW));
    assert!(!is_fresh_to_forward(NOW + window + 1, NOW));
    assert!(!is_fresh_to_forward(0, NOW));
    assert!(!is_fresh_to_forward(u64::MAX, NOW));
}

/// With a mean of 30 seconds: the largest number is the fraction nearest one, whose wait is
/// 4 nanoseconds; a half waits 30 times the logarithm of 2; a quarter twice that; and the
/// smallest numbers, of 63 and 64 leading zeros, wait 64 and 65 times it.
#[test]
fn forward_delay_is_the_mean_times_the_logarithm_of_two_for_each_halving() {
    let mean_delay = Duration::from_secs(30);
    assert_eq!(forward_delay(mean_delay, u64::MAX), Duration::from_nanos(4));
    assert_eq!(
        forward_delay(mean_delay, 1 << 63),
        Duration::from_nanos(20_794_410_000)
    );
    assert_eq!(
        forward_delay(mean_delay, 1 << 62),
        Duration::from_nanos(2 * 20_794_410_000)
    );
    // Three quarters is half way between a half and one: half the wait of a half.
    assert_eq!(
        forward_delay(mean_delay, 3 << 62),
        Duration::from_nanos(20_794_410_000 / 2)
    );
    assert_eq!(
        forward_delay(mean_delay, 1),
        Duration::from_nanos(64 * 20_794_410_000)
    );
    assert_eq!(
        forward_delay(mean_delay, 0),
        Duration::from_nanos(65 * 20_794_410_000)
    );
}

#[test]
fn forward_delay_that_cannot_be_represented_is_the_mean() {
    assert_eq!(forward_delay(Duration::MAX, 0), Duration::MAX);
}

/// The first `num_addresses` addresses of [`seen`], as one `Addr` holds them.
fn told(num_addresses: usize) -> Vec<SeenAddress> {
    (0..u16::try_from(num_addresses).unwrap())
        .map(seen)
        .collect()
}

#[test]
fn announcement_to_a_dialed_peer_is_due_from_the_start_and_then_after_its_delay() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, connected_at);
    assert!(exchange.is_announcement_due(connected_at));

    exchange.note_announcement(connected_at, DELAY);
    assert!(!exchange.is_announcement_due(connected_at + DELAY - Duration::from_nanos(1)));
    assert!(exchange.is_announcement_due(connected_at + DELAY));
}

#[test]
fn announcement_to_a_peer_that_dialed_waits_until_it_is_forwarded_addresses() {
    let connected_at = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Inbound, connected_at);
    assert!(!exchange.is_announcement_due(connected_at + DELAY));
    assert!(exchange.take_answer());
    assert!(exchange.is_announcement_due(connected_at));
}

/// The first announcement keeps what the peer knows, and each later one forgets it, so the
/// peer is forwarded an address it was told before.
#[test]
fn announcements_after_the_first_forget_what_the_peer_knows() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, now);
    assert!(exchange.queue_to_forward(seen(1), 0));
    assert_eq!(
        exchange.take_addresses_to_forward(now, DELAY),
        vec![seen(1)]
    );

    exchange.note_announcement(now, DELAY);
    assert!(!exchange.queue_to_forward(seen(1), 0));
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), vec![]);

    exchange.note_announcement(now, DELAY);
    exchange.queue_to_forward(seen(1), 0);
    assert_eq!(
        exchange.take_addresses_to_forward(now, DELAY),
        vec![seen(1)]
    );
}

/// An announcement put off, for want of an address to announce, waits as one made and leaves
/// what the peer knows, also after an announcement was made.
#[test]
fn announcement_put_off_waits_and_forgets_nothing_the_peer_knows() {
    let now = Instant::now();
    let mut exchange = AddressExchange::new(Direction::Outbound, now);
    exchange.note_announcement(now, DELAY);
    exchange.queue_to_forward(seen(1), 0);
    assert_eq!(
        exchange.take_addresses_to_forward(now, DELAY),
        vec![seen(1)]
    );

    exchange.put_off_announcement(now, DELAY);
    assert!(!exchange.is_announcement_due(now + DELAY - Duration::from_nanos(1)));
    assert!(exchange.is_announcement_due(now + DELAY));
    exchange.queue_to_forward(seen(1), 0);
    assert_eq!(exchange.take_addresses_to_forward(now, DELAY), vec![]);
}

const DELAY: Duration = Duration::from_secs(30);

/// The address `10.0.<host>` on port 9000, last seen at second 7.
fn seen(host: u16) -> SeenAddress {
    let [third, fourth] = host.to_be_bytes();
    SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([10, 0, third, fourth], 9000))),
        last_seen: 7,
    }
}
