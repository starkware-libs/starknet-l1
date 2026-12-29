use std::net::SocketAddr;

use starknet_pq_discovery::PeerAddress;

use super::*;

fn seen(last_octet: u8) -> SeenAddress {
    SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([8, 8, 8, last_octet], 1))),
        last_seen: 7,
    }
}

#[test]
fn a_new_cache_keeps_no_answer() {
    assert_eq!(
        AddressAnswerCache::default().answer_at(Instant::now()),
        None
    );
}

#[test]
fn an_answer_is_given_until_the_least_lifetime_and_the_random_time_are_over() {
    let start = Instant::now();
    let last_second = ANSWER_LIFETIME_SPREAD_SECS - 1;
    // A number at the spread chooses as zero does: the time added is always below it.
    for (random, added_secs) in [
        (0, 0),
        (1, 1),
        (last_second, last_second),
        (ANSWER_LIFETIME_SPREAD_SECS, 0),
        (u64::MAX, u64::MAX % ANSWER_LIFETIME_SPREAD_SECS),
    ] {
        let mut cache = AddressAnswerCache::default();
        cache.keep(vec![seen(1), seen(2)], start, random);
        let expires_at = start + MIN_ANSWER_LIFETIME + Duration::from_secs(added_secs);
        assert_eq!(cache.answer_at(start), Some(&[seen(1), seen(2)][..]));
        assert_eq!(
            cache.answer_at(expires_at - Duration::from_nanos(1)),
            Some(&[seen(1), seen(2)][..]),
            "{random}"
        );
        assert_eq!(cache.answer_at(expires_at), None, "{random}");
    }
}

#[test]
fn an_answer_kept_later_replaces_the_one_before() {
    let start = Instant::now();
    let mut cache = AddressAnswerCache::default();
    cache.keep(vec![seen(1)], start, 0);
    let later = start + MIN_ANSWER_LIFETIME;

    cache.keep(vec![seen(2)], later, 0);
    assert_eq!(cache.answer_at(later), Some(&[seen(2)][..]));
}

#[test]
fn an_empty_answer_is_not_kept_and_ends_the_one_before() {
    let start = Instant::now();
    let mut cache = AddressAnswerCache::default();
    cache.keep(Vec::new(), start, 0);
    assert_eq!(cache, AddressAnswerCache::default());

    cache.keep(vec![seen(1)], start, 0);
    cache.keep(Vec::new(), start, 0);
    assert_eq!(cache, AddressAnswerCache::default());
}
