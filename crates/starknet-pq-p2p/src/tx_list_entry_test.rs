use std::slice::from_ref;

use proptest::prelude::*;
use starknet_pq_ledger_core::{
    DecodeError, Encode, MAX_LOGICAL_KEYS, RoleLists, TxHash, decode_exact,
};

use crate::authorization_record::RecordSigners;
use crate::merkle::tx_list_root;
use crate::transaction::Transaction;
use crate::transaction::test_support::{TEST_NETWORK, key_hash, transaction};
use crate::tx_list_entry::test_support::{arb_entry_keys, keys};
use crate::tx_list_entry::{TxListEntry, listed_tx_hashes};

#[test]
fn test_entries_commit_both_ordered_lists_including_shared_keys() {
    let tx_hash = TxHash::from([1; 32]);
    let entry = TxListEntry {
        tx_hash,
        keys: keys(&[2, 3], &[2]),
    };
    let mut expected = vec![1; 32];
    expected.extend([2, 2]);
    expected.extend([2; 32]);
    expected.push(2);
    expected.extend([3; 32]);
    expected.extend([1, 2]);
    expected.extend([2; 32]);
    assert_eq!(entry.encode(), expected);
    assert_eq!(decode_exact::<TxListEntry>(&expected), Ok(entry.clone()));
    let root = tx_list_root(from_ref(&entry));
    for changed in [keys(&[2, 4], &[2]), keys(&[2, 3], &[]), keys(&[2], &[2, 3])] {
        assert_ne!(
            root,
            tx_list_root(&[TxListEntry {
                tx_hash,
                keys: changed
            }])
        );
    }
}

#[test]
fn test_decode_rejects_truncated_and_trailing_entry_bytes() {
    let mut bytes = TxListEntry {
        tx_hash: TxHash::from([1; 32]),
        keys: keys(&[2], &[3]),
    }
    .encode();
    // Transaction hash, then count, scheme and public key in each role.
    let mut start = 0;
    for needed in [32, 1, 1, 32, 1, 1, 32] {
        for remaining in 0..needed {
            assert_eq!(
                decode_exact::<TxListEntry>(&bytes[..start + remaining]),
                Err(DecodeError::UnexpectedEnd { needed, remaining }),
                "truncated at byte {}",
                start + remaining
            );
        }
        start += needed;
    }
    assert_eq!(start, bytes.len());
    bytes.push(0);
    assert_eq!(
        decode_exact::<TxListEntry>(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn test_decode_rejects_oversized_lists_and_unknown_key_schemes() {
    for (empty_sender, type_name, cap) in [
        (false, "RoleLists.sender", 12_u8),
        (true, "RoleLists.guardian", 6),
    ] {
        let mut bytes = vec![1; 32];
        if empty_sender {
            bytes.push(0);
        }
        bytes.push(cap + 1);
        assert_eq!(
            decode_exact::<TxListEntry>(&bytes),
            Err(DecodeError::LengthOverCap {
                type_name,
                len: u64::from(cap) + 1,
                cap: usize::from(cap),
            })
        );
        bytes.pop();
        bytes.extend([1, u8::MAX]);
        assert_eq!(
            decode_exact::<TxListEntry>(&bytes),
            Err(DecodeError::UnknownTag {
                type_name: "SignatureScheme",
                tag: u8::MAX,
            })
        );
    }
}

#[test]
fn test_decode_rejects_duplicate_and_out_of_order_keys_in_either_role() {
    let pair = keys(&[2, 3], &[]);
    let [lower, higher] = pair.sender() else {
        unreachable!("the fixture builds exactly two sender keys")
    };
    for guardian in [false, true] {
        for second in [higher, lower] {
            let mut bytes = vec![1; 32];
            if guardian {
                bytes.push(0);
            }
            bytes.push(2);
            higher.encode_to(&mut bytes);
            second.encode_to(&mut bytes);
            if !guardian {
                bytes.push(0);
            }
            assert_eq!(
                decode_exact::<TxListEntry>(&bytes),
                Err(DecodeError::Invalid {
                    type_name: "RoleLists",
                    reason: "public keys must increase strictly within each role",
                })
            );
        }
    }
}

#[test]
fn test_empty_and_full_lists_set_the_entry_size_bounds() {
    let all: Vec<_> = (0..u8::try_from(MAX_LOGICAL_KEYS).unwrap()).collect();
    for (signers, size) in [
        (keys(&[], &[]), TxListEntry::MIN_ENCODED_BYTES),
        (keys(&all, &all[..6]), TxListEntry::MAX_ENCODED_BYTES),
    ] {
        let entry = TxListEntry {
            tx_hash: TxHash::from([1; 32]),
            keys: signers,
        };
        let bytes = entry.encode();
        assert_eq!(bytes.len(), size);
        assert_eq!(decode_exact::<TxListEntry>(&bytes), Ok(entry));
    }
}

#[test]
fn test_the_entry_of_a_transaction_names_the_keys_of_its_signatures() {
    let signed = transaction(1, 0, 1, 2, 10);
    assert_eq!(
        TxListEntry::of_transaction(&signed, TEST_NETWORK).signers(),
        RecordSigners {
            owner: vec![key_hash(1)],
            custodian: vec![]
        }
    );

    let Transaction {
        body,
        authorization,
    } = signed;
    let guardians = transaction(3, 0, 1, 2, 10);
    let guardians = guardians.authorization.sender()[0].clone();
    let co_signed = Transaction {
        body: body.clone(),
        authorization: RoleLists::from_single_signers(
            Some(authorization.sender()[0].clone()),
            Some(guardians.clone()),
        ),
    };
    assert_eq!(
        TxListEntry::of_transaction(&co_signed, TEST_NETWORK).signers(),
        RecordSigners {
            owner: vec![key_hash(1)],
            custodian: vec![key_hash(3)]
        }
    );
    // The guardian's alone: the entry names its key alone. Its body is the owner's, which
    // this does not check.
    let guardian_alone = Transaction {
        body,
        authorization: RoleLists::from_single_signers(None, Some(guardians)),
    };
    assert_eq!(
        TxListEntry::of_transaction(&guardian_alone, TEST_NETWORK).signers(),
        RecordSigners {
            owner: vec![],
            custodian: vec![key_hash(3)]
        }
    );
}

proptest! {
    #[test]
    fn test_ordered_entries_round_trip(first in arb_entry_keys(), second in arb_entry_keys()) {
        let entries = [
            TxListEntry {
                tx_hash: TxHash::from([2; 32]),
                keys: first,
            },
            TxListEntry {
                tx_hash: TxHash::from([1; 32]),
                keys: second,
            },
        ];
        prop_assert_eq!(
            listed_tx_hashes(&entries),
            vec![TxHash::from([2; 32]), TxHash::from([1; 32])]
        );
        for entry in entries {
            let bytes = entry.encode();
            prop_assert_eq!(bytes.len(), entry.encoded_len());
            prop_assert_eq!(decode_exact::<TxListEntry>(&bytes), Ok(entry));
        }
    }
}
