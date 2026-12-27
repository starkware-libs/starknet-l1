use starknet_pq_ledger_core::{BoundedVec, Digest, PublicKey, RoleLists, TxHash};

use crate::proof_coverage::{covered_entries, is_covered};
use crate::transaction::SignatureScheme;
use crate::tx_list_entry::TxListEntry;
use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};

fn key(scheme: SignatureScheme, byte: u8) -> PublicKey {
    PublicKey::new(scheme, &[byte; 32]).unwrap()
}

fn listed(sender: Vec<PublicKey>, guardian: Vec<PublicKey>) -> TxListEntry {
    TxListEntry {
        tx_hash: TxHash(Digest([7; 32])),
        keys: RoleLists::new(
            BoundedVec::new(sender).unwrap(),
            BoundedVec::new(guardian).unwrap(),
        )
        .unwrap(),
    }
}

/// The schemes of a format that proves the two 128s schemes.
fn is_128s(scheme: SignatureScheme) -> bool {
    match scheme {
        SignatureScheme::SlhDsaSha2_128s | SignatureScheme::SlhBlake2s128s => true,
        SignatureScheme::SlhDsaSha2_128f | SignatureScheme::SlhBlake2s128f => false,
    }
}

#[test]
fn the_listed_keys_give_the_proof_its_entries_sender_first_each_under_its_scheme() {
    // Of two schemes, the greater hash first: the order is the list's, not the hashes'.
    let sender = [
        key(SignatureScheme::SlhDsaSha2_128s, 30),
        key(SignatureScheme::SlhBlake2s128s, 20),
    ];
    let guardian = key(SignatureScheme::SlhBlake2s128s, 5);
    let entry_of = |key: &PublicKey| TaggedAuthorizationEntry {
        entry: AuthorizationEntry {
            tx_hash: TxHash(Digest([7; 32])),
            key_hash: key.key_hash(),
        },
        scheme: key.scheme(),
    };
    let co_signed = listed(sender.to_vec(), vec![guardian.clone()]);
    assert!(is_covered(&co_signed.keys, is_128s));
    assert_eq!(
        covered_entries(&co_signed, is_128s),
        vec![
            entry_of(&sender[0]),
            entry_of(&sender[1]),
            entry_of(&guardian)
        ]
    );
    // A recovery is signed by the guardian alone.
    assert_eq!(
        covered_entries(&listed(vec![], vec![guardian.clone()]), is_128s),
        vec![entry_of(&guardian)]
    );
}

#[test]
fn one_key_of_a_scheme_the_format_does_not_prove_leaves_the_transaction_uncovered() {
    let proven = key(SignatureScheme::SlhBlake2s128s, 1);
    let unproven = key(SignatureScheme::SlhBlake2s128f, 2);
    for (sender, guardian) in [
        (vec![unproven.clone()], vec![]),
        (vec![proven.clone(), unproven.clone()], vec![]),
        (vec![unproven.clone()], vec![proven.clone()]),
        (vec![proven], vec![unproven.clone()]),
        (vec![], vec![unproven]),
    ] {
        let entry = listed(sender, guardian);
        assert!(!is_covered(&entry.keys, is_128s), "{:?}", entry.keys);
        assert_eq!(covered_entries(&entry, is_128s), vec![]);
        // Once the format proves every scheme, the same transaction is covered.
        assert!(is_covered(&entry.keys, |_| true), "{:?}", entry.keys);
    }
}
