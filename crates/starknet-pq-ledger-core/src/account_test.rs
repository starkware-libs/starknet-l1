use crate::account::{AccountRecord, CancelCount};
use crate::encoding::{Encode, decode_exact};
use crate::transaction::{Amount, Nonce};

#[test]
fn test_an_address_without_a_record_has_nothing_nonce_zero() {
    let record = AccountRecord::default();
    assert_eq!(record.balance, Amount(0));
    assert_eq!(record.nonce, Nonce(0));
    assert_eq!(record.waiting_fees, Amount(0));
    assert_eq!(record.cancel_count, CancelCount(0));
}

#[test]
fn test_a_cancel_count_advances_to_its_maximum_and_has_no_next_there() {
    assert_eq!(CancelCount(0).checked_next(), Some(CancelCount(1)));
    assert_eq!(
        CancelCount(u32::MAX - 1).checked_next(),
        Some(CancelCount(u32::MAX))
    );
    assert_eq!(CancelCount(u32::MAX).checked_next(), None);
}

#[test]
fn test_a_cancel_count_encodes_as_four_little_endian_bytes() {
    let count = CancelCount(0x0102_0304);
    assert_eq!(count.encode(), [4, 3, 2, 1]);
    assert_eq!(decode_exact::<CancelCount>(&[4, 3, 2, 1]), Ok(count));
}
