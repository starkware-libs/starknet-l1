use super::INVALID_ROLE_LIST;
use crate::{
    Authorization, BoundedVec, DecodeError, Encode, PublicKey, RoleListError, RoleLists, SchemeSet,
    Signature, SignaturePosition, SignatureScheme, SigningKey, TxHash, decode_exact,
};

#[test]
fn test_every_entry_signs_the_same_hash_and_the_commitment_keeps_both_roles() {
    let hash = TxHash::from([7; 32]);
    let sender = SigningKey::slh_blake2s_128f(&[1; 48])
        .authorize_tx(&hash)
        .unwrap();
    let guardian = SigningKey::slh_dsa_sha2_128f(&[2; 48])
        .authorize_tx(&hash)
        .unwrap();
    let signed = lists(vec![sender.clone()], vec![sender.clone(), guardian.clone()]).unwrap();
    let enabled = SchemeSet::new(&SignatureScheme::ALL).unwrap();
    assert_eq!(signed.verify_signatures(&hash, enabled), Ok(()));
    // The disabled guardian scheme takes precedence over the invalid sender signature.
    assert_eq!(
        signed.verify_signatures(&TxHash::from([8; 32]), SchemeSet::single(sender.scheme())),
        Err(RoleListError::DisabledScheme(SignaturePosition::Guardian(
            1
        )))
    );
    let bytes = [
        vec![1],
        sender.encode(),
        vec![2],
        sender.encode(),
        guardian.encode(),
    ]
    .concat();
    assert_eq!(signed.encode(), bytes);
    assert_eq!(
        decode_exact::<RoleLists<Authorization>>(&bytes),
        Ok(signed.clone())
    );
    let mut extra = bytes;
    extra.push(0);
    assert_eq!(
        decode_exact::<RoleLists<Authorization>>(&extra),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    let signers = signed.signers();
    let sender_key = sender.public_key().encode();
    let guardian_key = guardian.public_key().encode();
    assert_eq!(
        signers.encode(),
        [
            vec![1],
            sender_key.clone(),
            vec![2],
            sender_key,
            guardian_key
        ]
        .concat()
    );
    assert_eq!(
        decode_exact::<RoleLists<PublicKey>>(&signers.encode()),
        Ok(signers)
    );
    let wrong = SigningKey::slh_dsa_sha2_128f(&[2; 48])
        .authorize_tx(&TxHash::from([8; 32]))
        .unwrap();
    let invalid = lists(vec![sender.clone()], vec![sender, wrong]).unwrap();
    assert_eq!(
        invalid.verify_signatures(&hash, enabled),
        Err(RoleListError::InvalidSignature(
            SignaturePosition::Guardian(1)
        ))
    );
}

#[test]
fn test_ordering_ignores_the_signature_and_applies_within_each_role() {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let public = PublicKey::new(scheme, &[8; 32]).unwrap();
    let entry = |byte| {
        Authorization::new(
            public.clone(),
            Signature::new(scheme, &vec![byte; scheme.signature_bytes()]).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        lists(vec![entry(1), entry(2)], vec![]),
        Err(RoleListError::DuplicateSigner(SignaturePosition::Sender(1)))
    );
    let lower = PublicKey::new(scheme, &[1; 32]).unwrap();
    assert_eq!(
        lists(vec![], vec![public.clone(), lower]),
        Err(RoleListError::InvalidOrder(SignaturePosition::Guardian(1)))
    );
    let bytes = [vec![0, 2], public.encode(), public.encode()].concat();
    assert_eq!(
        decode_exact::<RoleLists<PublicKey>>(&bytes),
        Err(INVALID_ROLE_LIST)
    );
    assert_eq!(
        lists(vec![], vec![public.clone()]).unwrap().encode(),
        [vec![0, 1], public.encode()].concat()
    );
}

#[test]
fn test_both_signer_lists_round_trip_at_their_limit() {
    let keys: Vec<_> = (1..=12)
        .map(|byte| PublicKey::new(SignatureScheme::SlhBlake2s128s, &[byte; 32]).unwrap())
        .collect();
    let full = lists(keys.clone(), keys[..6].to_vec()).unwrap();
    let bytes = full.encode();
    assert_eq!(bytes.len(), 2 + 18 * 33);
    assert_eq!(decode_exact::<RoleLists<PublicKey>>(&bytes), Ok(full));
}

#[test]
fn test_decoding_bounds_each_list_before_reading_its_items() {
    for (bytes, type_name, cap) in [
        (vec![13], "RoleLists.sender", 12_u8),
        (vec![0, 7], "RoleLists.guardian", 6),
    ] {
        assert_eq!(
            decode_exact::<RoleLists<Authorization>>(&bytes),
            Err(DecodeError::LengthOverCap {
                type_name,
                len: u64::from(cap) + 1,
                cap: usize::from(cap)
            })
        );
    }
    assert_eq!(
        decode_exact::<RoleLists<Authorization>>(&[0]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
    assert_eq!(
        decode_exact::<RoleLists<Authorization>>(&[0, 1]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
}

fn lists<T: AsRef<PublicKey>>(
    sender: Vec<T>,
    guardian: Vec<T>,
) -> Result<RoleLists<T>, RoleListError> {
    RoleLists::new(
        BoundedVec::new(sender).unwrap(),
        BoundedVec::new(guardian).unwrap(),
    )
}
