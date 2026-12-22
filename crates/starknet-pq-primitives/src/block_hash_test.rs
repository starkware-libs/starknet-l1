use crate::block_hash::BlockHash;
use crate::{DIGEST_BYTES, DecodeError, Encode, decode_exact};

#[test]
fn test_a_block_hash_displays_as_hex_and_debugs_with_its_name() {
    let hash = BlockHash::from([0xab; DIGEST_BYTES]);
    assert_eq!(hash.to_string(), "ab".repeat(32));
    assert_eq!(
        format!("{hash:?}"),
        format!("BlockHash({})", "ab".repeat(32))
    );
    assert_eq!(hash.as_bytes(), &[0xab; DIGEST_BYTES]);
}

#[test]
fn test_a_block_hash_encodes_as_its_32_bytes_and_reads_back() {
    let mut bytes = [0u8; DIGEST_BYTES];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::try_from(index).expect("fewer than 256 bytes");
    }
    let hash = BlockHash::from(bytes);
    assert_eq!(hash.encode(), bytes.to_vec());
    assert_eq!(decode_exact::<BlockHash>(&bytes), Ok(hash));
}

#[test]
fn test_a_block_hash_of_the_wrong_length_is_refused() {
    assert_eq!(
        decode_exact::<BlockHash>(&[0u8; DIGEST_BYTES - 1]),
        Err(DecodeError::UnexpectedEnd {
            needed: DIGEST_BYTES,
            remaining: DIGEST_BYTES - 1
        })
    );
    assert_eq!(
        decode_exact::<BlockHash>(&[0u8; DIGEST_BYTES + 1]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}
