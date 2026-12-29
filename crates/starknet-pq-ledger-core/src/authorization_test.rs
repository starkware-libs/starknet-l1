//! How this crate uses its four schemes, SLH-DSA-SHA2 and SLH-BLAKE2s at the 128s and 128f
//! parameters: the scheme tags and sizes, the address preimage, key derivation from seeds, the
//! signed message and context strings, the encodings, and the errors. SLH-DSA-SHA2 itself is the
//! `slh-dsa` crate's, tested against the FIPS 205 vectors there, and the algorithms under
//! SLH-BLAKE2s are tested against them in `slh_dsa_test.rs`; the expected framings below are
//! spelled out, not taken from the constants under test.

use crate::slh_blake2s::Blake2sSlh;
use crate::slh_dsa as slh;
use slh_dsa::{ParameterSet, Sha2_128f, Sha2_128s};

use crate::authorization::{
    Authorization, MAX_AUTHORIZATION_BYTES, PublicKey, SchemeLengthError, SchemeMismatch,
    Signature, SignatureScheme, SigningKey, slh_blake2s_params,
};
use crate::{
    Address, DecodeError, Digest, DomainTag, Encode, KeyHash, LedgerHash, LedgerHasher, TxHash,
    decode_exact,
};

const SLH_DSA: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const SLH_BLAKE2S: SignatureScheme = SignatureScheme::SlhBlake2s128s;
const SLH_BLAKE2S_128F: SignatureScheme = SignatureScheme::SlhBlake2s128f;
const SLH_DSA_128F: SignatureScheme = SignatureScheme::SlhDsaSha2_128f;

#[test]
fn test_scheme_sizes_are_the_standards() {
    assert_eq!(SLH_DSA.public_key_bytes(), 32);
    assert_eq!(SLH_DSA.signature_bytes(), 7_856);
    assert_eq!(SLH_DSA.seed_bytes(), 48);
    // SLH-BLAKE2s has SLH-DSA-128s's sizes: only the hash differs.
    assert_eq!(SLH_BLAKE2S.public_key_bytes(), 32);
    assert_eq!(SLH_BLAKE2S.signature_bytes(), 7_856);
    assert_eq!(SLH_BLAKE2S.seed_bytes(), 48);
    // SLH-BLAKE2s-128f has 128f's sizes: a 17,088-byte signature, the same 32-byte key and seed.
    assert_eq!(SLH_BLAKE2S_128F.public_key_bytes(), 32);
    assert_eq!(SLH_BLAKE2S_128F.signature_bytes(), 17_088);
    assert_eq!(SLH_BLAKE2S_128F.seed_bytes(), 48);
    assert_eq!(SLH_DSA_128F.public_key_bytes(), 32);
    assert_eq!(SLH_DSA_128F.signature_bytes(), 17_088);
    assert_eq!(SLH_DSA_128F.seed_bytes(), 48);
    // A tag, then a 128f key and signature (either hash), 32 and 17,088 bytes, the longest pair.
    assert_eq!(MAX_AUTHORIZATION_BYTES, 1 + 32 + 17_088);
}

#[test]
fn test_scheme_tags_names_and_order_are_pinned() {
    assert_eq!(SLH_DSA.encode(), vec![1]);
    assert_eq!(decode_exact::<SignatureScheme>(&[1]), Ok(SLH_DSA));
    assert_eq!(SLH_BLAKE2S.encode(), vec![2]);
    assert_eq!(decode_exact::<SignatureScheme>(&[2]), Ok(SLH_BLAKE2S));
    assert_eq!(SLH_BLAKE2S_128F.encode(), vec![3]);
    assert_eq!(decode_exact::<SignatureScheme>(&[3]), Ok(SLH_BLAKE2S_128F));
    assert_eq!(SLH_DSA_128F.encode(), vec![4]);
    assert_eq!(decode_exact::<SignatureScheme>(&[4]), Ok(SLH_DSA_128F));
    assert_eq!(
        decode_exact::<SignatureScheme>(&[5]),
        Err(DecodeError::UnknownTag {
            type_name: "SignatureScheme",
            tag: 5
        })
    );
    assert_eq!(
        SignatureScheme::ALL,
        [SLH_DSA, SLH_BLAKE2S, SLH_BLAKE2S_128F, SLH_DSA_128F]
    );
    assert_eq!(SLH_DSA.to_string(), "SLH-DSA-SHA2-128s");
    assert_eq!(SLH_BLAKE2S.to_string(), "SLH-BLAKE2s-128s");
    assert_eq!(SLH_BLAKE2S_128F.to_string(), "SLH-BLAKE2s-128f");
    assert_eq!(SLH_DSA_128F.to_string(), "SLH-DSA-SHA2-128f");
}

#[test]
fn test_a_scheme_is_found_by_its_whole_name_in_any_case() {
    for scheme in SignatureScheme::ALL {
        for name in [
            scheme.name().to_owned(),
            scheme.name().to_ascii_lowercase(),
            scheme.name().to_ascii_uppercase(),
        ] {
            assert_eq!(
                SignatureScheme::from_name_ignoring_case(&name),
                Some(scheme),
                "{name}"
            );
        }
    }
    for name in [
        "",
        "SLH-BLAKE2s",
        " SLH-BLAKE2s-128s",
        "SLH-BLAKE2s-128s ",
        "slh_blake2s_128s",
    ] {
        assert_eq!(
            SignatureScheme::from_name_ignoring_case(name),
            None,
            "{name:?}"
        );
    }
}

/// Tag 0 was a lattice scheme's, with a 1,312-byte key and a 2,420-byte signature. The scheme is
/// removed and its tag is no scheme's: nothing that carries it decodes, at that scheme's lengths
/// or at the lengths of the schemes that stay.
#[test]
fn test_the_tag_of_the_removed_scheme_is_rejected() {
    let unknown_tag = || DecodeError::UnknownTag {
        type_name: "SignatureScheme",
        tag: 0,
    };
    assert_eq!(decode_exact::<SignatureScheme>(&[0]), Err(unknown_tag()));
    for key_bytes in [1_312, 32] {
        assert_eq!(
            decode_exact::<PublicKey>(&[vec![0], vec![7; key_bytes]].concat()),
            Err(unknown_tag()),
            "a {key_bytes}-byte key"
        );
    }
    for (key_bytes, signature_bytes) in [(1_312, 2_420), (32, 7_856)] {
        assert_eq!(
            decode_exact::<Authorization>(
                &[vec![0], vec![7; key_bytes + signature_bytes]].concat()
            ),
            Err(unknown_tag()),
            "a {key_bytes}-byte key and a {signature_bytes}-byte signature"
        );
    }
    // A signed authorization of a scheme that stays, with its tag set to the removed one.
    let mut bytes = key(SLH_BLAKE2S, 1)
        .authorize_tx(&TxHash(Digest([0x41; 32])))
        .encode();
    assert_eq!(bytes[0], 2);
    bytes[0] = 0;
    assert_eq!(decode_exact::<Authorization>(&bytes), Err(unknown_tag()));
}

#[test]
fn test_address_is_the_tagged_hash_of_the_scheme_tag_then_the_key() {
    for (scheme, tag) in [
        (SLH_DSA, 1u8),
        (SLH_BLAKE2S, 2),
        (SLH_BLAKE2S_128F, 3),
        (SLH_DSA_128F, 4),
    ] {
        let signing_key = key(scheme, 1);
        let mut preimage = vec![tag];
        preimage.extend(signing_key.public_key().as_bytes());
        let expected = LedgerHasher::hash(DomainTag::new("SNPQ/ADDRESS/v0"), &preimage);
        assert_eq!(signing_key.address(), Address(expected), "{scheme}");
        // The key hash the state keeps of a key is the same hash: a default account's address
        // is the hash of its one key.
        assert_eq!(
            signing_key.public_key().key_hash(),
            KeyHash(expected),
            "{scheme}"
        );
    }
}

#[test]
fn test_slh_dsa_seed_is_sk_seed_then_sk_prf_then_pk_seed() {
    let mut seed = [0u8; 48];
    seed[..16].fill(1);
    seed[16..32].fill(2);
    seed[32..].fill(3);
    for (public_key, expected) in [
        (
            SigningKey::slh_dsa_sha2_128s(&seed).public_key().clone(),
            crate_public_key::<Sha2_128s>(),
        ),
        (
            SigningKey::slh_dsa_sha2_128f(&seed).public_key().clone(),
            crate_public_key::<Sha2_128f>(),
        ),
    ] {
        assert_eq!(
            public_key.as_bytes(),
            expected.as_slice(),
            "{}",
            public_key.scheme()
        );
        // The public key is PK.seed || PK.root, so it starts with the seed's last third.
        assert_eq!(&public_key.as_bytes()[..16], &[3; 16]);
    }
}

/// The `slh-dsa` crate's public key of parameter set `P` for the seed parts 1, 2 and 3.
fn crate_public_key<P: ParameterSet>() -> Vec<u8> {
    let signing_key = slh_dsa::SigningKey::<P>::slh_keygen_internal(&[1; 16], &[2; 16], &[3; 16]);
    let verifying_key: &slh_dsa::VerifyingKey<P> = signing_key.as_ref();
    verifying_key.to_bytes().to_vec()
}

#[test]
fn test_slh_blake2s_key_is_slh_keygen_over_blake2s_and_signs_the_pure_message() {
    let mut seed = [0u8; 48];
    seed[..16].fill(1);
    seed[16..32].fill(2);
    seed[32..].fill(3);
    let signing_key = SigningKey::slh_blake2s_128s(&seed);
    let pk_root = slh::keygen_internal::<Blake2sSlh>(&slh::SMALL_128, &[1; 16], &[3; 16]);
    assert_eq!(
        signing_key.public_key().as_bytes(),
        [[3; 16], pk_root].concat().as_slice()
    );
    // Pure signing: 0x00, the context's length and the context, then the transaction hash.
    let authorization = signing_key.authorize_tx(&TxHash(Digest([0x42; 32])));
    let message = [
        [0u8, 24].as_slice(),
        b"SNPQ/TX-AUTHORIZATION/v0",
        &[0x42; 32],
    ]
    .concat();
    assert!(slh::verify_internal::<Blake2sSlh>(
        &slh::SMALL_128,
        &message,
        authorization.signature().as_bytes(),
        &[3; 16],
        &pk_root
    ));
}

#[test]
fn test_from_seed_checks_the_seed_length_of_the_scheme() {
    assert_eq!(
        SigningKey::from_seed(SLH_DSA, &[3; 48])
            .expect("48 bytes")
            .public_key(),
        SigningKey::slh_dsa_sha2_128s(&[3; 48]).public_key()
    );
    assert_eq!(
        SigningKey::from_seed(SLH_BLAKE2S, &[3; 48])
            .expect("48 bytes")
            .public_key(),
        SigningKey::slh_blake2s_128s(&[3; 48]).public_key()
    );
    assert_eq!(
        SigningKey::from_seed(SLH_DSA_128F, &[3; 48])
            .expect("48 bytes")
            .public_key(),
        SigningKey::slh_dsa_sha2_128f(&[3; 48]).public_key()
    );
    let error = SigningKey::from_seed(SLH_DSA, &[3; 32]).expect_err("32 bytes");
    assert_eq!(
        error,
        SchemeLengthError {
            scheme: SLH_DSA,
            expected: 48,
            len: 32
        }
    );
    assert_eq!(
        error.to_string(),
        "SLH-DSA-SHA2-128s needs 48 bytes, got 32"
    );
    assert_eq!(
        SigningKey::from_seed(SLH_BLAKE2S, &[3; 49]).map(|key| key.address()),
        Err(SchemeLengthError {
            scheme: SLH_BLAKE2S,
            expected: 48,
            len: 49
        })
    );
}

#[test]
fn test_tx_authorizations_sign_the_hash_under_their_context() {
    for scheme in SignatureScheme::ALL {
        let signing_key = key(scheme, 1);
        let tx_authorization = signing_key.authorize_tx(&TxHash(Digest([0x42; 32])));
        assert_eq!(tx_authorization.scheme(), scheme);
        assert_eq!(tx_authorization.public_key(), signing_key.public_key());
        assert!(
            scheme_verifies(&tx_authorization, &[0x42; 32], b"SNPQ/TX-AUTHORIZATION/v0"),
            "{scheme}"
        );
        assert!(
            tx_authorization.is_valid_signature(&TxHash(Digest([0x42; 32]))),
            "{scheme}"
        );
        // Nor does it verify for another transaction.
        assert!(
            !tx_authorization.is_valid_signature(&TxHash(Digest([0x43; 32]))),
            "{scheme}"
        );
    }
}

#[test]
fn test_signing_is_deterministic() {
    for scheme in SignatureScheme::ALL {
        let signing_key = key(scheme, 1);
        let tx_hash = TxHash(Digest([0x45; 32]));
        assert_eq!(
            signing_key.authorize_tx(&tx_hash),
            signing_key.authorize_tx(&tx_hash),
            "{scheme}"
        );
    }
}

/// Known answers for a second implementation to check itself against: for every scheme and two
/// fixed seeds and transaction hashes, the public key, the address and the SHA-256 of the encoded
/// authorization (the tag, the key, then the signature).
///
/// Byte `i` of a seed is `seed_start + 7 * i` and byte `i` of a transaction hash is
/// `tx_hash_start + 13 * i`, both modulo 256.
///
/// The expected values were made outside this crate, by the `l1_account` module of
/// `starknet-innovation/krusty-kms`, an implementation written apart from this one, which pins
/// them. SLH-BLAKE2s has no official vectors, so that agreement is what its values rest on. The
/// SLH-DSA-SHA2 ones are also what OpenSSL 4.1.1 gives, signing deterministically
/// (`deterministic:1`) the transaction hash under the context string, with a key made from the
/// seed (`hexseed`).
#[test]
fn test_keys_addresses_and_authorizations_of_fixed_seeds_are_pinned() {
    // (seed_start, tx_hash_start), then per scheme, in the order of `SignatureScheme::ALL`: the
    // public key, the address and the SHA-256 of the encoded authorization.
    let cases = [
        (
            (0x03, 0x07),
            [
                [
                    "e3eaf1f8ff060d141b222930373e454c3580d790d683de5d070271577d4096ac",
                    "c56ee1829809b718c49ec51a6f296c7518c797bb049a5f2b92e0625075ae881d",
                    "e4680815c69b59e6a8cbd7732fd6c29910d55b0812a12c6965605901d5a11195",
                ],
                [
                    "e3eaf1f8ff060d141b222930373e454c6728e95292efa3fd3b7b5cd5cb7c1dd9",
                    "9a3d967f00bfa35c728ee3283c3ce1513b1f2021731638f8f24d0ee852f3581f",
                    "831c1303e36f5a97174fb38102387ca299380e02e27254075e7d2a7642567446",
                ],
                [
                    "e3eaf1f8ff060d141b222930373e454c0a079f61722f6992d40d1777000af86a",
                    "8c2d04d6ca661ea3b1592fdbaabd4bb390a5996dfba0e798fbcb515328efb190",
                    "ea1fb42f839a652cefc49ac37bd566a6fa1a47698dc099c71735ddd0290fc9aa",
                ],
                [
                    "e3eaf1f8ff060d141b222930373e454ce0162108708242c8bb9e84102021181a",
                    "c141a706b5d014a15f642402766ceb0dc101f9081f8d8b1ae7720d760211f0e0",
                    "04ef442de43c544b7570b7137a3a18d6e0a291f52903f56e22a0c50f84c6bc44",
                ],
            ],
        ),
        (
            (0xa5, 0x11),
            [
                [
                    "858c939aa1a8afb6bdc4cbd2d9e0e7ee0bd3a21e665002d7e09ccbfa21214f6c",
                    "89a6ca47dca13d74c2747ec91eb09dda9292f1e27166b5e3c3a11b8edbfc9b0d",
                    "d62494e701fc106bf2cd1090ce7ea14fb3cd57c03f2d833a251db72806605aea",
                ],
                [
                    "858c939aa1a8afb6bdc4cbd2d9e0e7ee2872ec721708e3aa07e5bcd199e77627",
                    "f50f860beaf8af73773b26767e66c0d630b7aa013be78a72640570efd554e4b2",
                    "82811e2a035169903391faeddd806f3c445d60a973e455271a1f9e4e183f6c25",
                ],
                [
                    "858c939aa1a8afb6bdc4cbd2d9e0e7eeac2f91dc6801f02a4f9c8160139e90ef",
                    "8f4bda07129fd98861382b57656f9fe6608a9fee2477581f814c8efe9528b7b6",
                    "bd3bbc12d9f49ec28b863aa545ba64fe8b488414acb0ba071df82150be114a68",
                ],
                [
                    "858c939aa1a8afb6bdc4cbd2d9e0e7ee0804f5274083573193812f23f993256a",
                    "f5779f3811160b75a29e5ce38369c89ea96ebf0f43efb4cea9b1ec9d49333aa7",
                    "46ceac1c0f829fb0e41c99019ea8b1670e84d593b767418f6288325fb166c500",
                ],
            ],
        ),
    ];
    for ((seed_start, tx_hash_start), expected_of_schemes) in cases {
        let seed: [u8; 48] = std::array::from_fn(|index| arithmetic_byte(seed_start, 7, index));
        let tx_hash = TxHash(Digest(std::array::from_fn(|index| {
            arithmetic_byte(tx_hash_start, 13, index)
        })));
        for (scheme, [public_key, address, authorization_sha256]) in
            SignatureScheme::ALL.into_iter().zip(expected_of_schemes)
        {
            let signing_key = SigningKey::from_seed(scheme, &seed).expect("48 bytes");
            let authorization = signing_key.authorize_tx(&tx_hash);
            let case = format!("{scheme}, seed from {seed_start:#04x}");
            assert_eq!(
                lower_hex(signing_key.public_key().as_bytes()),
                public_key,
                "{case}"
            );
            assert_eq!(
                lower_hex(&signing_key.address().encode()),
                address,
                "{case}"
            );
            assert_eq!(
                lower_hex(&<sha2::Sha256 as sha2::Digest>::digest(
                    authorization.encode()
                )),
                authorization_sha256,
                "{case}"
            );
        }
    }
}

#[test]
fn test_tampered_signature_is_invalid() {
    for scheme in SignatureScheme::ALL {
        let signing_key = key(scheme, 1);
        let tx_hash = TxHash(Digest([0x49; 32]));
        let authorization = signing_key.authorize_tx(&tx_hash);
        // SLH-DSA's randomizer R, which is any 16 bytes.
        let tampered = with_signature_bytes(&authorization, |bytes| bytes[0] ^= 1);
        assert!(!tampered.is_valid_signature(&tx_hash), "{scheme}");
    }
}

#[test]
fn test_all_ones_is_a_signature_of_nothing() {
    // Every SLH byte string of the right length is a signature encoding, so none is refused as
    // malformed: it is invalid.
    for scheme in SignatureScheme::ALL {
        let signing_key = key(scheme, 1);
        let tx_hash = TxHash(Digest([0x4a; 32]));
        let authorization = signing_key.authorize_tx(&tx_hash);
        let all_ones = with_signature_bytes(&authorization, |bytes| bytes.fill(0xff));
        assert!(!all_ones.is_valid_signature(&tx_hash), "{scheme}");
    }
}

#[test]
#[should_panic(expected = "a Signature has its scheme's signature size")]
fn test_a_signature_of_another_length_than_its_scheme_s_panics() {
    let tx_hash = TxHash(Digest([0x4b; 32]));
    let mut authorization = key(SignatureScheme::SlhDsaSha2_128s, 1).authorize_tx(&tx_hash);
    // `Signature::new` refuses this length. It is set here, as in a type that broke its rule.
    authorization.signature.bytes = Box::from([0; 3]);
    let _ = authorization.is_valid_signature(&tx_hash);
}

#[test]
fn test_key_and_signature_must_be_of_one_scheme() {
    // The two 128s schemes have keys and signatures of the same lengths, so only the tags tell them
    // apart.
    let slh_blake2s_key = key(SLH_BLAKE2S, 1).public_key().clone();
    let slh_dsa_signature =
        Signature::new(SLH_DSA, &[0; 7_856]).expect("an SLH-DSA signature is 7,856 bytes");
    let error = Authorization::new(slh_blake2s_key, slh_dsa_signature).expect_err("two schemes");
    assert_eq!(
        error,
        SchemeMismatch {
            key: SLH_BLAKE2S,
            signature: SLH_DSA
        }
    );
    assert_eq!(
        error.to_string(),
        "a SLH-BLAKE2s-128s key with a SLH-DSA-SHA2-128s signature"
    );
}

#[test]
fn test_keys_and_signatures_must_have_their_schemes_length() {
    assert_eq!(
        PublicKey::new(SLH_DSA, &[0; 33]),
        Err(SchemeLengthError {
            scheme: SLH_DSA,
            expected: 32,
            len: 33
        })
    );
    assert_eq!(
        Signature::new(SLH_BLAKE2S, &[0; 7_855]),
        Err(SchemeLengthError {
            scheme: SLH_BLAKE2S,
            expected: 7_856,
            len: 7_855
        })
    );
}

#[test]
fn test_authorization_encodes_as_the_tag_the_key_then_the_signature_and_round_trips() {
    // The tag, then the length: one tag byte, the key and the signature.
    for (scheme, tag, encoded_len) in [
        (SLH_DSA, 1u8, 1 + 32 + 7_856),
        (SLH_BLAKE2S, 2, 1 + 32 + 7_856),
        (SLH_BLAKE2S_128F, 3, 1 + 32 + 17_088),
        (SLH_DSA_128F, 4, 1 + 32 + 17_088),
    ] {
        let authorization = key(scheme, 1).authorize_tx(&TxHash(Digest([0x4b; 32])));
        let mut expected = vec![tag];
        expected.extend(authorization.public_key().as_bytes());
        expected.extend(authorization.signature().as_bytes());
        assert_eq!(authorization.encode(), expected);
        assert_eq!(
            expected.len(),
            1 + scheme.public_key_bytes() + scheme.signature_bytes()
        );
        // Computed without encoding, and within the longest of any scheme.
        assert_eq!(authorization.encoded_len(), encoded_len);
        assert_eq!(expected.len(), encoded_len);
        assert!(encoded_len <= MAX_AUTHORIZATION_BYTES);
        assert_eq!(decode_exact::<Authorization>(&expected), Ok(authorization));
    }
}

#[test]
fn test_truncated_or_unknown_authorizations_are_rejected() {
    // An SLH-DSA tag and key with the signature one byte short.
    let mut bytes = vec![1];
    bytes.extend([0; 32 + 7_855]);
    assert_eq!(
        decode_exact::<Authorization>(&bytes),
        Err(DecodeError::UnexpectedEnd {
            needed: 7_856,
            remaining: 7_855
        })
    );
    // One byte long instead.
    bytes.extend([0; 2]);
    assert_eq!(
        decode_exact::<Authorization>(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    // Under the SLH-DSA-SHA2-128f tag, the signature is 128f's and far longer.
    bytes[0] = 4;
    assert_eq!(
        decode_exact::<Authorization>(&bytes),
        Err(DecodeError::UnexpectedEnd {
            needed: 17_088,
            remaining: 7_857
        })
    );
    bytes[0] = 5;
    assert_eq!(
        decode_exact::<Authorization>(&bytes),
        Err(DecodeError::UnknownTag {
            type_name: "SignatureScheme",
            tag: 5
        })
    );
    assert_eq!(
        decode_exact::<PublicKey>(&[2, 1, 2]),
        Err(DecodeError::UnexpectedEnd {
            needed: 32,
            remaining: 2
        })
    );
}

#[test]
fn test_debug_shows_schemes_and_addresses_never_key_material() {
    for scheme in SignatureScheme::ALL {
        let signing_key = key(scheme, 1);
        let address = signing_key.address();
        assert_eq!(
            format!("{signing_key:?}"),
            format!("SigningKey({scheme}, address={address})")
        );
        assert_eq!(
            format!("{:?}", signing_key.public_key()),
            format!("PublicKey({scheme}, address={address})")
        );
    }
    let mut signature_bytes = [0; 7_856];
    signature_bytes[..8].copy_from_slice(&[0, 1, 2, 3, 0xa4, 0xb5, 0xc6, 0xd7]);
    assert_eq!(
        format!(
            "{:?}",
            Signature::new(SLH_BLAKE2S, &signature_bytes).expect("7,856 bytes")
        ),
        "Signature(SLH-BLAKE2s-128s, 00010203a4b5c6d7…)"
    );
}

/// SLH-DSA-SHA2-128s hashes the signing seed with SHA-256, so the hasher must wipe its state
/// when dropped. That is `sha2`'s `zeroize` feature, which this crate turns on; with it off
/// the bound below does not hold and this does not compile.
#[test]
fn test_the_sha_256_hasher_wipes_its_state_on_drop() {
    fn wiped_on_drop<Hasher: zeroize::ZeroizeOnDrop>() {}
    wiped_on_drop::<sha2::Sha256>();
}

/// Byte `index` of the sequence that starts at `start` and grows by `step`, modulo 256.
fn arithmetic_byte(start: u8, step: u8, index: usize) -> u8 {
    let index = u8::try_from(index).expect("an index into a seed or a hash, under 256");
    // Modular by its definition.
    start.wrapping_add(index.wrapping_mul(step))
}

/// `bytes` in lowercase hex.
fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A key of `scheme` from a seed filled with `byte`.
fn key(scheme: SignatureScheme, byte: u8) -> SigningKey {
    SigningKey::from_seed(scheme, &vec![byte; scheme.seed_bytes()]).expect("the scheme's length")
}

/// `authorization` with its signature bytes changed by `change`.
fn with_signature_bytes(
    authorization: &Authorization,
    change: impl FnOnce(&mut Vec<u8>),
) -> Authorization {
    let mut bytes = authorization.signature().as_bytes().to_vec();
    change(&mut bytes);
    let signature = Signature::new(authorization.scheme(), &bytes).expect("same length");
    Authorization::new(authorization.public_key().clone(), signature).expect("same scheme")
}

/// Whether the scheme's crate, called directly, accepts `authorization`'s signature on `message`
/// under `context`.
fn scheme_verifies(authorization: &Authorization, message: &[u8], context: &[u8]) -> bool {
    let key_bytes = authorization.public_key().as_bytes();
    let signature_bytes = authorization.signature().as_bytes();
    match authorization.scheme() {
        scheme @ (SignatureScheme::SlhBlake2s128s | SignatureScheme::SlhBlake2s128f) => {
            slh::verify_internal::<Blake2sSlh>(
                slh_blake2s_params(scheme),
                &slh::pure_message(context, message).expect("a short context"),
                signature_bytes,
                key_bytes[..16].try_into().expect("PK.seed"),
                key_bytes[16..].try_into().expect("PK.root"),
            )
        }
        SignatureScheme::SlhDsaSha2_128s => {
            crate_verifies::<Sha2_128s>(key_bytes, signature_bytes, message, context)
        }
        SignatureScheme::SlhDsaSha2_128f => {
            crate_verifies::<Sha2_128f>(key_bytes, signature_bytes, message, context)
        }
    }
}

/// Whether the `slh-dsa` crate, at parameter set `P`, accepts the signature.
fn crate_verifies<P: ParameterSet>(
    key_bytes: &[u8],
    signature_bytes: &[u8],
    message: &[u8],
    context: &[u8],
) -> bool {
    let verifying_key = slh_dsa::VerifyingKey::<P>::try_from(key_bytes).expect("key size");
    let signature = slh_dsa::Signature::<P>::try_from(signature_bytes).expect("signature size");
    verifying_key
        .try_verify_with_context(message, context, &signature)
        .is_ok()
}

#[cfg(feature = "serde")]
#[test]
fn test_a_public_key_writes_its_scheme_by_name_and_its_bytes_as_hex() {
    let names = [
        "slh_dsa_sha2_128s",
        "slh_blake2s_128s",
        "slh_blake2s_128f",
        "slh_dsa_sha2_128f",
    ];
    for (scheme, name) in SignatureScheme::ALL.into_iter().zip(names) {
        let bytes: Vec<u8> = (0..scheme.public_key_bytes())
            .map(|index| u8::try_from(index).unwrap())
            .collect();
        let key = PublicKey::new(scheme, &bytes).unwrap();
        let mut hex = String::from("0x");
        for byte in &bytes {
            hex.push_str(&format!("{byte:02x}"));
        }
        assert_eq!(
            serde_json::to_value(&key).unwrap(),
            serde_json::json!({"scheme": name, "public_key": hex})
        );
    }
}
