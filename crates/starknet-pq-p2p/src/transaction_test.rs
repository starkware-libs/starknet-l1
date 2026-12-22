use crate::transaction::test_support::TEST_NETWORK;
use starknet_pq_ledger_core::{
    Decode, DecodeError, Encode, LedgerHash, LedgerHasher, Reader, SchemeSet, action_max_cost,
    decode_exact,
};

use super::test_support::*;
use super::*;

#[test]
fn a_transaction_round_trips_and_a_reader_stops_right_after_it() {
    let tx = transaction(1, 0, 5, 2, 100);
    let bytes = tx.encode();
    assert_eq!(bytes.len(), size_bytes(&tx));
    assert!(bytes.len() <= MAX_TRANSACTION_BYTES);
    assert_eq!(decode_exact::<Transaction>(&bytes), Ok(tx.clone()));
    // Inside a longer message, the reader stops right after the transaction.
    let mut framed = bytes.clone();
    framed.extend_from_slice(&7u64.to_le_bytes());
    let mut reader = Reader::new(&framed);
    assert_eq!(Transaction::decode_from(&mut reader), Ok(tx));
    assert_eq!(reader.read_u64(), Ok(7));
    assert_eq!(reader.remaining_len(), 0);
}

#[test]
fn a_truncated_transaction_is_an_unexpected_end() {
    let bytes = transaction(1, 0, 5, 2, 100).encode();
    assert!(matches!(
        decode_exact::<Transaction>(&bytes[..bytes.len() - 1]),
        Err(DecodeError::UnexpectedEnd { .. })
    ));
}

#[test]
fn the_hash_covers_the_body_and_the_digest_covers_the_authorization() {
    let tx = transaction(1, 0, 5, 2, 100);
    assert_eq!(
        tx.authorization
            .verify_signatures(&tx.tx_hash(TEST_NETWORK), SchemeSet::single(TEST_SCHEME)),
        Ok(())
    );
    // The same body signed by another key: the same hash, another authorization.
    let other = signed_by(7, tx.body.clone());
    assert_eq!(tx.tx_hash(TEST_NETWORK), other.tx_hash(TEST_NETWORK));
    let digest_of = |transaction: &Transaction| {
        let Transaction { authorization, .. } = transaction;
        AuthorizationDigest(LedgerHasher::hash(
            AUTHORIZATION_DIGEST_TAG,
            &authorization.encode(),
        ))
    };
    assert_eq!(authorization_digest(&tx), digest_of(&tx));
    assert_eq!(authorization_digest(&other), digest_of(&other));
    assert_ne!(authorization_digest(&tx), authorization_digest(&other));
    // The body names no key, so the signature of any key verifies on it: whether the key is
    // the sender's is for execution, which reads the sender's policy.
    assert_eq!(
        other.authorization.sender()[0].public_key().key_hash(),
        key_hash(7)
    );
    assert_eq!(
        other
            .authorization
            .verify_signatures(&other.tx_hash(TEST_NETWORK), SchemeSet::single(TEST_SCHEME)),
        Ok(())
    );
    assert_ne!(
        tx.tx_hash(TEST_NETWORK),
        transaction(1, 1, 5, 2, 100).tx_hash(TEST_NETWORK)
    );
    assert_ne!(
        tx.tx_hash(TEST_NETWORK),
        transaction(1, 0, 6, 2, 100).tx_hash(TEST_NETWORK)
    );
}

#[test]
fn the_first_transfer_costs_the_same_as_a_later_one() {
    let first = body(1, 0, 5, 2, 100);
    assert_eq!(gas_of(&first, 0), one_transfer_gas());
    assert_eq!(gas_of(&first, 1), one_transfer_gas_creating());
    assert_eq!(first.price.0, 5);
    let gas = u128::from(one_transfer_gas_creating().0);
    assert_eq!(
        action_max_cost(&first, one_transfer_gas_creating()),
        Some(Amount(100 + gas * 5))
    );
}

/// The table the test helpers read key hashes from holds, for each seed, the hash of the key
/// the helpers sign with. Derives every key of the table.
#[test]
fn the_pinned_key_hashes_are_the_keys() {
    assert_eq!(PINNED_KEY_HASHES.len(), 43);
    for &(seed, key_hash_hex) in PINNED_KEY_HASHES {
        let derived = signing_key(seed).public_key().key_hash();
        // `Display`: 64 lowercase hex digits, no `0x`.
        assert_eq!(derived.to_string(), key_hash_hex, "seed {seed}");
        assert_eq!(key_hash(seed), derived, "seed {seed}");
    }
    // A seed the table does not hold has its key derived.
    assert!(PINNED_KEY_HASHES.iter().all(|(seed, _)| *seed != 250));
    assert_eq!(key_hash(250), signing_key(250).public_key().key_hash());
    // A transaction's sender is the address of its account's key, and its signature verifies
    // for that key.
    let tx = transaction(1, 0, 5, 2, 100);
    assert_eq!(tx.body.sender, signing_key(1).public_key().address());
    assert_eq!(
        tx.authorization.sender()[0].public_key().key_hash(),
        key_hash(1)
    );
    assert_eq!(
        tx.authorization
            .verify_signatures(&tx.tx_hash(TEST_NETWORK), SchemeSet::single(TEST_SCHEME)),
        Ok(())
    );
}
