use itertools::chain;
use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_ledger_core::{Decode, DecodeError, Encode, SignatureScheme, decode_exact};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};

use crate::tx_signature::TxSignature;

fn signature(scheme: SignatureScheme) -> TxSignature {
    let mut generator = FakeTxGenerator::with_scheme(21, scheme);
    TxSignature::of_transaction(FAKE_NETWORK, &generator.action_transaction().transaction)
        .expect("the owner signs alone")
}

#[test]
fn test_the_entry_is_the_transaction_hash_with_the_hash_and_scheme_of_the_key_that_signed() {
    let mut generator = FakeTxGenerator::with_scheme(21, SignatureScheme::SlhBlake2s128s);
    let (sender, signer) = (generator.account(), generator.account());
    let body = generator.tx_body(&sender);
    let tx_hash = body.tx_hash(FAKE_NETWORK);
    // Signed by a key that is not the sender's: the entry names the key that signed.
    let signature = TxSignature::of_transaction(FAKE_NETWORK, &signer.sign_action(body))
        .expect("the owner signs alone");
    assert_eq!(
        signature.entry(),
        TaggedAuthorizationEntry {
            entry: AuthorizationEntry {
                tx_hash,
                key_hash: signer.signing_key().public_key().key_hash(),
            },
            scheme: SignatureScheme::SlhBlake2s128s,
        }
    );
    // Each scheme's entry is under its own scheme.
    for scheme in SignatureScheme::ALL {
        assert_eq!(self::signature(scheme).entry().scheme, scheme);
    }
}

#[test]
fn test_a_transaction_with_one_signature_gives_it_and_one_both_sign_gives_none() {
    let mut generator = FakeTxGenerator::with_scheme(21, SignatureScheme::SlhBlake2s128s);
    let (owner, guardian) = (generator.account(), generator.account());
    let body = generator.tx_body(&owner);
    let tx_hash = body.tx_hash(FAKE_NETWORK);
    // The guardian's alone is the transaction's one signature, as the owner's alone is.
    let guardian_alone = guardian.sign_as_guardian(body.clone());
    assert_eq!(
        TxSignature::of_transaction(FAKE_NETWORK, &guardian_alone)
            .map(|signature| signature.entry()),
        Some(TaggedAuthorizationEntry {
            entry: AuthorizationEntry {
                tx_hash,
                key_hash: guardian.signing_key().public_key().key_hash(),
            },
            scheme: SignatureScheme::SlhBlake2s128s,
        })
    );
    // Both sign: two signatures, so there is no one signature to give.
    let both = owner.co_sign_action(body, &guardian);
    assert_eq!(TxSignature::of_transaction(FAKE_NETWORK, &both), None);
}

#[test]
fn test_the_encoding_is_the_transaction_hash_then_the_authorization_and_round_trips() {
    for scheme in SignatureScheme::ALL {
        let signature = signature(scheme);
        let encoded = signature.encode();
        let expected: Vec<u8> = chain!(
            *signature.tx_hash.as_bytes(),
            signature.authorization.encode()
        )
        .collect();
        assert_eq!(encoded, expected);
        assert_eq!(decode_exact::<TxSignature>(&encoded), Ok(signature));
    }
}

#[test]
fn test_truncated_and_extended_encodings_are_refused() {
    let encoded = signature(SignatureScheme::SlhBlake2s128s).encode();
    for len in [0, 31, 32, 33, encoded.len() - 1] {
        assert!(
            matches!(
                decode_exact::<TxSignature>(&encoded[..len]),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "a prefix of {len} bytes"
        );
    }
    let mut extended = encoded;
    extended.push(0);
    assert_eq!(
        decode_exact::<TxSignature>(&extended),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    // `Decode` is in scope for the trait method the round trip uses.
    let _ = <TxSignature as Decode>::decode_from;
}
