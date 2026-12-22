#![expect(
    clippy::disallowed_types,
    reason = "checks the ledger hash against BLAKE2s itself"
)]

use blake2::Digest as _;

use crate::hash::{
    Blake2s256, DIGEST_BYTES, Digest, DomainTag, LedgerHash, MAX_DOMAIN_TAG_BYTES, domain_prefix,
    hash_encoded, hash_pair,
};

#[test]
fn test_hash_is_blake2s_of_the_length_prefixed_preimage() {
    let tag = DomainTag::new("SNPQ/TEST-A/v0");
    let mut expected_preimage = vec![14, 0, 0, 0];
    expected_preimage.extend_from_slice(b"SNPQ/TEST-A/v0payload");
    assert_eq!(
        tagged_preimage(tag.as_str().as_bytes(), b"payload"),
        expected_preimage
    );
    assert_eq!(
        Blake2s256::hash(tag, b"payload"),
        blake2s_256(&expected_preimage)
    );
}

#[test]
fn test_domain_prefix_is_the_tag_length_then_the_tag() {
    assert_eq!(
        domain_prefix(DomainTag::new("SNPQ/TEST-A/v0")),
        [&[14, 0, 0, 0], b"SNPQ/TEST-A/v0".as_slice()].concat()
    );
    assert_eq!(domain_prefix(DomainTag::new("")), [0, 0, 0, 0]);
    assert_eq!(domain_prefix(DomainTag::new("é")), [2, 0, 0, 0, 0xc3, 0xa9]);
}

#[test]
fn test_hash_prepends_exactly_the_domain_prefix() {
    // The hash writes the prefix in parts and code rebuilding a preimage uses `domain_prefix`:
    // the two must agree, for an empty, a multi-byte and the longest allowed tag.
    let longest: &'static str = "t".repeat(MAX_DOMAIN_TAG_BYTES).leak();
    for tag in ["", "é", "SNPQ/TEST-A/v0", longest] {
        let domain = DomainTag::new(tag);
        let preimage = [domain_prefix(domain).as_slice(), b"payload"].concat();
        assert_eq!(
            Blake2s256::hash(domain, b"payload"),
            blake2s_256(&preimage),
            "{} byte tag",
            tag.len()
        );
    }
}

#[test]
fn test_empty_data_hashes_the_prefix_and_tag_alone() {
    assert_eq!(
        Blake2s256::hash(DomainTag::new("ab"), b""),
        blake2s_256(&[2, 0, 0, 0, b'a', b'b'])
    );
}

#[test]
fn test_length_prefix_separates_tag_from_data() {
    // Without the prefix, ("ab", "c") and ("a", "bc") would both hash the bytes "abc".
    assert_eq!(
        Blake2s256::hash(DomainTag::new("ab"), b"c"),
        blake2s_256(&[2, 0, 0, 0, b'a', b'b', b'c'])
    );
    assert_eq!(
        Blake2s256::hash(DomainTag::new("a"), b"bc"),
        blake2s_256(&[1, 0, 0, 0, b'a', b'b', b'c'])
    );
}

#[test]
fn test_empty_tag_still_writes_a_zero_length_prefix() {
    assert_eq!(
        Blake2s256::hash(DomainTag::new(""), b"data"),
        blake2s_256(&[0, 0, 0, 0, b'd', b'a', b't', b'a'])
    );
}

#[test]
fn test_tag_length_counts_utf8_bytes_not_characters() {
    // "é" is one character but two UTF-8 bytes.
    let tag = DomainTag::new("é");
    assert_eq!(
        Blake2s256::hash(tag, b"x"),
        blake2s_256(&tagged_preimage("é".as_bytes(), b"x"))
    );
    assert_eq!(tagged_preimage("é".as_bytes(), b"x")[..4], [2, 0, 0, 0]);
}

#[test]
fn test_digest_formats_as_lowercase_hex() {
    let mut bytes = [0u8; DIGEST_BYTES];
    bytes[0] = 0xab;
    bytes[31] = 0x01;
    let digest = Digest(bytes);
    let expected_hex = format!("ab{}01", "00".repeat(30));
    assert_eq!(digest.to_string(), expected_hex);
    assert_eq!(format!("{digest:?}"), format!("Digest({expected_hex})"));
}

#[test]
fn test_longest_allowed_tag_is_accepted() {
    let longest: &'static str = "a".repeat(MAX_DOMAIN_TAG_BYTES).leak();
    let tag = DomainTag::new(longest);
    assert_eq!(tag.as_str().len(), MAX_DOMAIN_TAG_BYTES);
    // The 259-byte preimage spans several BLAKE2s blocks.
    let mut expected_preimage = vec![255, 0, 0, 0];
    expected_preimage.extend_from_slice(longest.as_bytes());
    assert_eq!(Blake2s256::hash(tag, b""), blake2s_256(&expected_preimage));
}

#[test]
#[should_panic(expected = "domain tag longer than MAX_DOMAIN_TAG_BYTES")]
fn test_overlong_tag_is_rejected() {
    let overlong: &'static str = "a".repeat(MAX_DOMAIN_TAG_BYTES + 1).leak();
    let _ = DomainTag::new(overlong);
}

#[test]
#[should_panic(expected = "domain tag longer than MAX_DOMAIN_TAG_BYTES")]
fn test_tag_cap_counts_utf8_bytes_not_characters() {
    // 128 characters, but 256 bytes: one byte over the cap.
    let overlong: &'static str = "é".repeat(128).leak();
    let _ = DomainTag::new(overlong);
}

/// Unkeyed BLAKE2s-256 with no domain tag, for building expected digests in these tests. It is
/// not part of the crate's API, but nothing stops other code from calling `blake2` directly and
/// skipping domain separation: review has to catch that.
fn blake2s_256(data: &[u8]) -> Digest {
    Digest(blake2::Blake2s256::digest(data).into())
}

/// The exact preimage of a tagged hash: 4-byte little-endian tag length, tag, data.
fn tagged_preimage(tag: &[u8], data: &[u8]) -> Vec<u8> {
    let mut preimage = u32::try_from(tag.len())
        .expect("short tag")
        .to_le_bytes()
        .to_vec();
    preimage.extend_from_slice(tag);
    preimage.extend_from_slice(data);
    preimage
}

#[test]
fn test_hash_encoded_hashes_the_canonical_encoding() {
    let tag = DomainTag::new("SNPQ/TEST-A/v0");
    assert_eq!(
        hash_encoded(tag, &0x0102_u64),
        Blake2s256::hash(tag, &[2, 1, 0, 0, 0, 0, 0, 0])
    );
}

#[test]
fn test_hash_pair_hashes_left_then_right_and_order_matters() {
    let tag = DomainTag::new("SNPQ/TEST-A/v0");
    let left = Digest([1; DIGEST_BYTES]);
    let right = Digest([2; DIGEST_BYTES]);
    assert_eq!(
        hash_pair(tag, &left, &right),
        Blake2s256::hash(tag, &[[1; DIGEST_BYTES], [2; DIGEST_BYTES]].concat())
    );
    assert_ne!(hash_pair(tag, &left, &right), hash_pair(tag, &right, &left));
}
