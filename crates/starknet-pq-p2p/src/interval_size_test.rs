use crate::interval_size::{IntervalSize, MAX_INTERVAL_TXS};
use crate::proven_ranges_reply::MAX_PROVEN_RANGES_PER_REPLY;
use starknet_pq_authorization_proof::MAX_INTERVAL_ENTRIES;

const fn size(num_ranges: u64, num_txs: u64, num_entries: u64) -> IntervalSize {
    IntervalSize {
        num_ranges,
        num_txs,
        num_entries,
    }
}

#[test]
fn an_interval_fits_one_reply_up_to_each_cap_and_not_past_it() {
    let max_ranges = u64::try_from(MAX_PROVEN_RANGES_PER_REPLY).unwrap();
    assert!(IntervalSize::EMPTY.fits_one_reply());
    assert!(size(max_ranges, MAX_INTERVAL_TXS, MAX_INTERVAL_ENTRIES).fits_one_reply());
    assert!(!size(max_ranges + 1, MAX_INTERVAL_TXS, MAX_INTERVAL_ENTRIES).fits_one_reply());
    assert!(!size(max_ranges, MAX_INTERVAL_TXS + 1, MAX_INTERVAL_ENTRIES).fits_one_reply());
    assert!(!size(max_ranges, MAX_INTERVAL_TXS, MAX_INTERVAL_ENTRIES + 1).fits_one_reply());
}

#[test]
fn sizes_add_field_by_field_and_a_count_past_the_largest_is_no_size() {
    assert_eq!(
        size(1, 2, 3).checked_plus(size(10, 20, 30)),
        Some(size(11, 22, 33))
    );
    assert_eq!(
        size(u64::MAX - 1, 0, 0).checked_plus(size(1, 0, 0)),
        Some(size(u64::MAX, 0, 0))
    );
    for overflowing in [size(1, 0, 0), size(0, 1, 0), size(0, 0, 1)] {
        assert_eq!(
            size(u64::MAX, u64::MAX, u64::MAX).checked_plus(overflowing),
            None
        );
    }
}
