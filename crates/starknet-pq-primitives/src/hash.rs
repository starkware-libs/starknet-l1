//! The ledger hash `H` behind a trait, with BLAKE2s-256 as its only implementation. It is the
//! hash of everything the protocol hashes but three things that fix their own hash: a signature
//! scheme's internals, the Bitcoin-format proof of work, and the proof system (a fold's output
//! and its commitments, which a proof format fixes). Those never go through [`LedgerHasher`].
//!
//! Every use of the hash has its own [`DomainTag`], written before the data. The preimage of
//! `H(tag, data)` is exactly:
//!
//! 1. the tag's length in bytes (of its UTF-8 encoding), as a 4-byte little-endian integer;
//! 2. the tag's bytes;
//! 3. the data.
//!
//! BLAKE2s personalization would be the natural alternative, but the in-circuit BLAKE2s of the
//! proving stack fixes its parameter block, so a prefix is the only form a circuit can
//! reproduce.

#![expect(
    clippy::disallowed_types,
    reason = "this module defines the ledger hash, the one place that names its implementation"
)]

use core::fmt;
#[cfg(feature = "serde")]
use serde::{Serialize, Serializer};

use blake2::Digest as _;

use crate::encoding::{Decode, DecodeError, Encode, Reader};

/// Length in bytes of a ledger hash output.
pub const DIGEST_BYTES: usize = 32;

/// Longest allowed domain tag, in bytes.
pub const MAX_DOMAIN_TAG_BYTES: usize = 255;

/// Output of the ledger hash. Prints as 64 lowercase hex digits with no prefix; `Debug` wraps
/// that as `Digest(<hex>)`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Digest(pub [u8; DIGEST_BYTES]);

impl Digest {
    /// The digest's raw bytes.
    pub const fn as_bytes(&self) -> &[u8; DIGEST_BYTES] {
        &self.0
    }
}

/// 64 lowercase hex digits, no `0x` prefix.
impl fmt::Display for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// `Digest(<hex>)`, with the hex as in `Display`.
impl fmt::Debug for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Digest({self})")
    }
}

impl Encode for Digest {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.as_bytes());
    }
}

impl Decode for Digest {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self(reader.take_array::<DIGEST_BYTES>()?))
    }
}

#[cfg(feature = "serde")]
/// `0x` and the digest's 64 lowercase hex digits.
impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("0x{self}"))
    }
}

/// Implements for `$name`, a `struct $name(pub Digest)`, what every hash identifier has and no
/// derive gives: `From<[u8; DIGEST_BYTES]>`, `Deref` and `DerefMut` to the digest, `Debug` as
/// `$name(<hex>)`, `Display` as the digest's hex, and the digest's encoding.
#[macro_export]
macro_rules! impl_digest_newtype {
    ($name:ident) => {
        impl ::core::convert::From<[u8; $crate::DIGEST_BYTES]> for $name {
            fn from(bytes: [u8; $crate::DIGEST_BYTES]) -> Self {
                Self($crate::Digest(bytes))
            }
        }

        impl ::core::ops::Deref for $name {
            type Target = $crate::Digest;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl ::core::ops::DerefMut for $name {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.0
            }
        }

        impl ::core::fmt::Debug for $name {
            fn fmt(&self, formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                write!(formatter, concat!(stringify!($name), "({})"), self.0)
            }
        }

        impl ::core::fmt::Display for $name {
            fn fmt(&self, formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                ::core::fmt::Display::fmt(&self.0, formatter)
            }
        }

        impl $crate::Encode for $name {
            fn encode_to(&self, out: &mut ::std::vec::Vec<u8>) {
                $crate::Encode::encode_to(&self.0, out);
            }
        }

        impl $crate::Decode for $name {
            fn decode_from(
                reader: &mut $crate::Reader<'_>,
            ) -> ::core::result::Result<Self, $crate::DecodeError> {
                <$crate::Digest as $crate::Decode>::decode_from(reader).map(Self)
            }
        }
    };
}

/// A domain-separation tag: one per use of the ledger hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainTag(&'static str);

impl DomainTag {
    /// Creates a tag.
    ///
    /// # Panics
    ///
    /// If `tag` is longer than [`MAX_DOMAIN_TAG_BYTES`] bytes. A tag built in a `const` context,
    /// as every protocol tag is, turns this into a compile error; a tag built at run time panics.
    pub const fn new(tag: &'static str) -> Self {
        assert!(
            tag.len() <= MAX_DOMAIN_TAG_BYTES,
            "domain tag longer than MAX_DOMAIN_TAG_BYTES"
        );
        Self(tag)
    }

    /// The tag's text.
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

/// The bytes the ledger hash writes before the data of `H(domain, data)`: the tag's length in
/// bytes (of its UTF-8 encoding) as a 4-byte little-endian integer, then the tag's bytes. Code
/// that rebuilds a ledger hash preimage, such as a circuit, prepends exactly these.
pub fn domain_prefix(domain: DomainTag) -> Vec<u8> {
    let (tag_len, tag) = domain_prefix_parts(domain);
    [tag_len.as_slice(), tag].concat()
}

/// The two parts of [`domain_prefix`]: the tag's length as 4 little-endian bytes, and the tag's
/// bytes. The hash writes them one after the other, so hashing allocates nothing.
fn domain_prefix_parts(domain: DomainTag) -> ([u8; 4], &'static [u8]) {
    let tag = domain.as_str().as_bytes();
    let tag_len = u32::try_from(tag.len()).expect("DomainTag::new caps tags at 255 bytes");
    (tag_len.to_le_bytes(), tag)
}

/// A domain-separated hash function.
pub trait LedgerHash {
    /// Hashes `data` under `domain`. The preimage is [`domain_prefix`] of `domain`, then `data`.
    fn hash(domain: DomainTag, data: &[u8]) -> Digest;
}

/// BLAKE2s with a 256-bit output, unkeyed and without salt or personalization (RFC 7693).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blake2s256;

impl LedgerHash for Blake2s256 {
    fn hash(domain: DomainTag, data: &[u8]) -> Digest {
        let (tag_len, tag) = domain_prefix_parts(domain);
        let mut hasher = blake2::Blake2s256::new();
        hasher.update(tag_len);
        hasher.update(tag);
        hasher.update(data);
        Digest(hasher.finalize().into())
    }
}

/// `H(domain, value)` over `value`'s canonical encoding. The encoding is unambiguous (see
/// `encoding`), so two values give one preimage only if they are equal.
pub fn hash_encoded(domain: DomainTag, value: &impl Encode) -> Digest {
    LedgerHasher::hash(domain, &value.encode())
}

/// `H(domain, left || right)`: an inner node of a Merkle tree, or any other pair of digests.
/// Both halves are [`DIGEST_BYTES`] bytes, so the preimage splits back into the pair one way only.
pub fn hash_pair(domain: DomainTag, left: &Digest, right: &Digest) -> Digest {
    let mut preimage = [0; 2 * DIGEST_BYTES];
    let (left_half, right_half) = preimage.split_at_mut(DIGEST_BYTES);
    left_half.copy_from_slice(left.as_bytes());
    right_half.copy_from_slice(right.as_bytes());
    LedgerHasher::hash(domain, &preimage)
}

/// The ledger hash `H` used throughout the protocol.
///
/// Protocol code hashes through this alias and the [`LedgerHash`] trait and never names
/// [`Blake2s256`], which clippy refuses outside this module (`disallowed-types` in
/// `clippy.toml`). Replacing the hash is then a new [`LedgerHash`] implementation and repointing
/// this alias; the authorization circuit, which rebuilds two of these hashes, must follow.
/// Outputs stay [`DIGEST_BYTES`] bytes unless [`Digest`] changes too.
pub type LedgerHasher = Blake2s256;

#[cfg(test)]
#[path = "hash_test.rs"]
mod hash_test;
