use proptest::prelude::*;

use crate::block_time::MAX_BLOCK_TIMESTAMP;
use crate::delayed_transfer::{DelayedTransfer, DelayedTransferError, DelayedTransferKey};
use crate::encoding::{DecodeError, Encode, decode_exact};
use crate::hash::{DIGEST_BYTES, Digest};
use crate::transaction::{Amount, MAX_RECIPIENTS, Transfer, Transfers, TxHash};
use crate::{Address, CancelCount};

fn address(byte: u8) -> Address {
    Address(Digest([byte; DIGEST_BYTES]))
}

fn transfers_to(num_recipients: usize) -> Transfers {
    Transfers::new(
        (0..num_recipients)
            .map(|index| Transfer {
                recipient: address(u8::try_from(index).unwrap()),
                amount: Amount(500),
            })
            .collect(),
    )
    .unwrap()
}

fn delayed_transfer(
    num_records_paid_for: u8,
    transfers: Transfers,
) -> Result<DelayedTransfer, DelayedTransferError> {
    DelayedTransfer::new(
        TxHash(Digest([3; DIGEST_BYTES])),
        address(1),
        1_700_000_000,
        CancelCount(4),
        Amount(0x0506),
        num_records_paid_for,
        transfers,
    )
}

#[test]
fn test_a_key_is_its_release_time_then_its_sequence_number_big_endian() {
    let key = DelayedTransferKey {
        release_time: 0x0102_0304_0506_0708,
        sequence_number: 0x090a_0b0c_0d0e_0f10,
    };
    let bytes = key.to_bytes();
    assert_eq!(
        bytes,
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
    assert_eq!(DelayedTransferKey::from_bytes(bytes), key);
}

#[test]
fn test_keys_order_by_release_time_then_by_sequence_number() {
    let key = |release_time, sequence_number| DelayedTransferKey {
        release_time,
        sequence_number,
    };
    let in_order = [
        key(0, 0),
        key(0, 1),
        key(0, u64::MAX),
        key(1, 0),
        // A low byte of the release time outweighs every byte of the sequence number.
        key(255, 7),
        key(256, 0),
        key(u64::MAX, 0),
        key(u64::MAX, u64::MAX),
    ];
    for pair in in_order.windows(2) {
        assert!(
            pair[0] < pair[1],
            "{:?} is not below {:?}",
            pair[0],
            pair[1]
        );
        assert!(pair[0].to_bytes() < pair[1].to_bytes());
    }
}

#[test]
fn test_the_successor_of_a_key_is_the_least_key_above_it() {
    let key = |release_time, sequence_number| DelayedTransferKey {
        release_time,
        sequence_number,
    };
    assert_eq!(key(5, 0).successor(), Some(key(5, 1)));
    assert_eq!(key(5, u64::MAX - 1).successor(), Some(key(5, u64::MAX)));
    // The last sequence number of a release time is followed by the next release time.
    assert_eq!(key(5, u64::MAX).successor(), Some(key(6, 0)));
    assert_eq!(
        key(u64::MAX, u64::MAX - 1).successor(),
        Some(key(u64::MAX, u64::MAX))
    );
    // The greatest key has none above it.
    assert_eq!(key(u64::MAX, u64::MAX).successor(), None);
}

#[test]
fn test_a_delayed_transfer_encodes_as_its_fields_then_the_transfers() {
    let transfers = transfers_to(1);
    let delayed = delayed_transfer(1, transfers.clone()).unwrap();
    let mut expected = vec![3; 32];
    expected.extend_from_slice(&[1; 32]);
    expected.extend_from_slice(&1_700_000_000_u64.to_le_bytes());
    expected.extend_from_slice(&4_u32.to_le_bytes());
    expected.extend_from_slice(&0x0506_u128.to_le_bytes());
    expected.push(1);
    expected.extend_from_slice(&transfers.encode());
    let bytes = delayed.encode();
    assert_eq!(bytes, expected);
    // The size the design gives for a transfer to one recipient (2.1).
    assert_eq!(bytes.len(), 142);
    assert_eq!(decode_exact::<DelayedTransfer>(&bytes), Ok(delayed));
}

#[test]
fn test_request_time_accepts_the_last_block_timestamp_and_rejects_one_past_it() {
    let requested_at = |requested_at| {
        DelayedTransfer::new(
            TxHash(Digest([3; DIGEST_BYTES])),
            address(1),
            requested_at,
            CancelCount(4),
            Amount(0),
            1,
            transfers_to(2),
        )
    };
    let latest_request = requested_at(MAX_BLOCK_TIMESTAMP).unwrap();
    let mut bytes = latest_request.encode();
    assert_eq!(decode_exact::<DelayedTransfer>(&bytes), Ok(latest_request));

    let invalid_timestamp = MAX_BLOCK_TIMESTAMP + 1;
    assert_eq!(
        requested_at(invalid_timestamp),
        Err(DelayedTransferError::InvalidTimestamp {
            requested_at: invalid_timestamp,
        })
    );
    // The request timestamp follows the transaction hash and sender address.
    bytes[64..72].copy_from_slice(&invalid_timestamp.to_le_bytes());
    assert_eq!(
        decode_exact::<DelayedTransfer>(&bytes),
        Err(DecodeError::Invalid {
            type_name: "DelayedTransfer",
            reason: "a stored time is at most the last timestamp a block may carry",
        })
    );
}

#[test]
fn test_a_delayed_transfer_reads_back_its_fields() {
    let delayed = delayed_transfer(1, transfers_to(2)).unwrap();
    assert_eq!(delayed.tx_hash(), TxHash(Digest([3; DIGEST_BYTES])));
    assert_eq!(delayed.sender(), address(1));
    assert_eq!(delayed.requested_at(), 1_700_000_000);
    assert_eq!(delayed.cancel_count(), CancelCount(4));
    assert_eq!(delayed.num_records_paid_for(), 1);
    assert_eq!(delayed.transfers(), &transfers_to(2));
}

#[test]
fn test_as_many_records_as_transfers_are_accepted_and_one_more_is_refused() {
    for num_transfers in [0, 1, MAX_RECIPIENTS] {
        let transfers = transfers_to(num_transfers);
        let at_the_bound = u8::try_from(num_transfers).unwrap();
        let delayed = delayed_transfer(at_the_bound, transfers.clone()).unwrap();
        assert_eq!(delayed.num_records_paid_for(), at_the_bound);
        assert_eq!(
            delayed_transfer(at_the_bound + 1, transfers),
            Err(DelayedTransferError::MoreRecordsThanTransfers)
        );
        // The same in bytes: the count follows the two digests, the time, the
        // cancel count and the fee.
        let mut bytes = delayed.encode();
        assert_eq!(bytes[92], at_the_bound);
        bytes[92] = at_the_bound + 1;
        assert_eq!(
            decode_exact::<DelayedTransfer>(&bytes),
            Err(DecodeError::Invalid {
                type_name: "DelayedTransfer",
                reason: "more records paid for than transfers",
            })
        );
    }
    assert_eq!(
        DelayedTransferError::MoreRecordsThanTransfers.to_string(),
        "more records paid for than transfers"
    );
}

#[test]
fn test_more_transfers_than_a_transaction_carries_are_refused_before_they_are_read() {
    let mut bytes = delayed_transfer(0, transfers_to(0)).unwrap().encode();
    *bytes.last_mut().unwrap() = u8::try_from(MAX_RECIPIENTS + 1).unwrap();
    assert_eq!(
        decode_exact::<DelayedTransfer>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "DelayedTransfer.transfers",
            len: 17,
            cap: 16,
        })
    );
}

#[test]
fn test_a_truncated_or_padded_delayed_transfer_is_rejected() {
    let bytes = delayed_transfer(1, transfers_to(2)).unwrap().encode();
    for len in 0..bytes.len() {
        assert!(
            matches!(
                decode_exact::<DelayedTransfer>(&bytes[..len]),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "a prefix of {len} bytes did not fail as truncated"
        );
    }
    let mut padded = bytes;
    padded.push(0);
    assert_eq!(
        decode_exact::<DelayedTransfer>(&padded),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

fn arbitrary_key() -> impl Strategy<Value = DelayedTransferKey> {
    (any::<u64>(), any::<u64>()).prop_map(|(release_time, sequence_number)| DelayedTransferKey {
        release_time,
        sequence_number,
    })
}

fn arbitrary_delayed_transfer() -> impl Strategy<Value = DelayedTransfer> {
    (
        any::<[u8; DIGEST_BYTES]>(),
        any::<u8>(),
        0..=MAX_BLOCK_TIMESTAMP,
        any::<u32>(),
        any::<u128>(),
        proptest::collection::vec((any::<u8>(), 1_u128..), 0..=MAX_RECIPIENTS),
        any::<proptest::sample::Index>(),
    )
        .prop_map(
            |(tx_hash, sender, requested_at, cancel_count, fee, pairs, num_records)| {
                let transfers: Vec<Transfer> = pairs
                    .into_iter()
                    .map(|(recipient, amount)| Transfer {
                        recipient: address(recipient),
                        amount: Amount(amount),
                    })
                    .collect();
                // Any count from none to one per transfer.
                let num_records_paid_for =
                    u8::try_from(num_records.index(transfers.len() + 1)).unwrap();
                DelayedTransfer::new(
                    TxHash(Digest(tx_hash)),
                    address(sender),
                    requested_at,
                    CancelCount(cancel_count),
                    Amount(fee),
                    num_records_paid_for,
                    Transfers::new(transfers).unwrap(),
                )
                .unwrap()
            },
        )
}

proptest! {
    #[test]
    fn test_every_key_round_trips(key in arbitrary_key()) {
        prop_assert_eq!(DelayedTransferKey::from_bytes(key.to_bytes()), key);
    }

    /// No key lies between a key and its successor.
    #[test]
    fn test_no_key_is_between_a_key_and_its_successor(key in arbitrary_key(), other in arbitrary_key()) {
        match key.successor() {
            Some(successor) => {
                prop_assert!(key < successor);
                prop_assert!(other <= key || successor <= other);
            }
            None => prop_assert!(other <= key),
        }
    }

    /// The table is read in the order of its key bytes, so that order must be the keys'.
    #[test]
    fn test_the_bytes_of_two_keys_order_as_the_keys_do(
        first in arbitrary_key(),
        second in arbitrary_key(),
    ) {
        prop_assert_eq!(first.to_bytes().cmp(&second.to_bytes()), first.cmp(&second));
    }

    #[test]
    fn test_every_delayed_transfer_round_trips(delayed in arbitrary_delayed_transfer()) {
        prop_assert_eq!(decode_exact::<DelayedTransfer>(&delayed.encode()), Ok(delayed));
    }

    /// No two byte strings are one delayed transfer: bytes that decode are the encoding of
    /// what they decode to.
    #[test]
    fn test_bytes_that_decode_as_a_delayed_transfer_are_its_encoding(
        delayed in arbitrary_delayed_transfer(),
        position in any::<proptest::sample::Index>(),
        byte in any::<u8>(),
    ) {
        let mut bytes = delayed.encode();
        let position = position.index(bytes.len());
        bytes[position] = byte;
        if let Ok(decoded) = decode_exact::<DelayedTransfer>(&bytes) {
            prop_assert_eq!(decoded.encode(), bytes);
        }
    }
}
