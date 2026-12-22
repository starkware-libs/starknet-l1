//! Canonical encodings, the ledger hash and identifiers shared by the ledger, miners
//! and proof-of-work validation.

mod address;
mod block_hash;
mod decimal_string_json;
pub mod encoding;
pub mod hash;
mod height;
pub mod lower_hex;

pub use address::Address;
pub use block_hash::BlockHash;
pub use encoding::{
    BoundedBytes, BoundedVec, Decode, DecodeError, Encode, OverCapError, Reader, decode_exact,
    decode_list, decode_option, decode_option_with, encode_len, encode_list, encode_option,
    encode_option_with,
};
pub use hash::{
    DIGEST_BYTES, Digest, DomainTag, LedgerHash, LedgerHasher, MAX_DOMAIN_TAG_BYTES, hash_encoded,
    hash_pair,
};
pub use height::Height;
pub use lower_hex::{HEX_PREFIX, lower_hex_digit_value, push_lower_hex, to_prefixed_hex};
