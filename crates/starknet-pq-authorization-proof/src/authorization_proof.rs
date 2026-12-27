//! The values of an authorization proof that the peer protocol fixes (design §8): the tag
//! that names a proof's format, the most bytes a proof takes, the entries a proof is of with
//! the digest of a list of them, the output of a proof, and how many entries one reply
//! of proven ranges holds at most.
//!
//! The protocol crate does not know how a proof is made or checked: the prover workspace makes
//! proofs of these formats, and a node checks one through the verifier it is given
//! ([`crate::proof_verifier::ProofVerifier`]).

use core::fmt;

use starknet_pq_ledger_core::domain_tags::AUTHORIZATION_LIST_TAG;
use starknet_pq_ledger_core::{
    BoundedBytes, DIGEST_BYTES, Decode, DecodeError, Digest, Encode, KeyHash, LedgerHash,
    LedgerHasher, Reader, SignatureScheme, TxHash,
};

/// Longest proof, in bytes. The standard format's proof is 1,185,676 bytes (design §8.1).
pub const MAX_AUTHORIZATION_PROOF_BYTES: usize = 2 * 1024 * 1024;

/// The bytes of a proof: at least one, and at most [`MAX_AUTHORIZATION_PROOF_BYTES`]. No proof
/// is empty, so no value of this type is: what holds one can be written and read back.
///
/// Encoded as a `u32` length, then the bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProofBytes(BoundedBytes<MAX_AUTHORIZATION_PROOF_BYTES>);

impl ProofBytes {
    /// Wraps `bytes`.
    ///
    /// # Errors
    ///
    /// [`ProofBytesError`] for no bytes, or more than [`MAX_AUTHORIZATION_PROOF_BYTES`].
    pub fn new(bytes: Vec<u8>) -> Result<Self, ProofBytesError> {
        if bytes.is_empty() {
            return Err(ProofBytesError::Empty);
        }
        let num_bytes = bytes.len();
        BoundedBytes::new(bytes)
            .map(Self)
            .map_err(|_| ProofBytesError::TooLong { num_bytes })
    }

    /// The bytes; never empty.
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    /// Reads length-prefixed proof bytes named `type_name` for error messages. The length is
    /// checked against the cap before any byte is read.
    ///
    /// # Errors
    ///
    /// [`DecodeError::LengthOverCap`] for a length over the cap, [`DecodeError::Empty`] for a
    /// length of zero, [`DecodeError::UnexpectedEnd`] for fewer bytes than the length.
    pub fn decode_named(
        reader: &mut Reader<'_>,
        type_name: &'static str,
    ) -> Result<Self, DecodeError> {
        let bytes = BoundedBytes::decode_named(reader, type_name)?;
        if bytes.is_empty() {
            return Err(DecodeError::Empty { type_name });
        }
        Ok(Self(bytes))
    }
}

impl Encode for ProofBytes {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

/// Bytes that are not a proof's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofBytesError {
    /// No bytes.
    Empty,
    /// More than [`MAX_AUTHORIZATION_PROOF_BYTES`] bytes: `num_bytes` of them.
    TooLong { num_bytes: usize },
}

impl fmt::Display for ProofBytesError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "a proof has at least one byte"),
            Self::TooLong { num_bytes } => write!(
                formatter,
                "{num_bytes} bytes, over the {MAX_AUTHORIZATION_PROOF_BYTES} of a proof"
            ),
        }
    }
}

impl std::error::Error for ProofBytesError {}

/// Most entries of the ranges in one reply of proven ranges (design §8.5, §8.10): how many
/// signatures a node executes in memory before it knows they were there. A protocol value: a
/// node refuses a reply with more. Provisional, to be tuned once execution speed is measured.
pub const MAX_INTERVAL_ENTRIES: u64 = 262_144;

/// The public output of a proof (design §8.1, §8.4): of a range's entries, which is the
/// range's digest, or of a chain proof, which is the fold of the chain proof before it with
/// the next range's digest. The verifier computes it; the protocol crate carries and stores it.
///
/// Encoded as its 32 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProofOutput(pub [u8; DIGEST_BYTES]);

impl Encode for ProofOutput {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }
}

impl Decode for ProofOutput {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self(reader.take_array::<DIGEST_BYTES>()?))
    }
}

/// The format tag of the standard proof (design §8.1): `AuthorizationProofConfig::standard` of
/// the prover workspace.
pub const STANDARD_PROOF_FORMAT: u8 = 0;

/// Bytes one entry adds to the digest's preimage: the transaction hash, then the key hash.
pub const AUTHORIZATION_ENTRY_BYTES: usize = 2 * DIGEST_BYTES;

/// What a proof states of one signature (design §8.1): a key with hash `key_hash` signed the
/// transaction `tx_hash`. The key hash identifies the tagged public key that signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AuthorizationEntry {
    pub tx_hash: TxHash,
    pub key_hash: KeyHash,
}

impl AuthorizationEntry {
    /// The entry's preimage bytes: the transaction hash's 32 bytes, then the key hash's 32.
    pub fn to_bytes(&self) -> [u8; AUTHORIZATION_ENTRY_BYTES] {
        let mut bytes = [0; AUTHORIZATION_ENTRY_BYTES];
        bytes[..DIGEST_BYTES].copy_from_slice(self.tx_hash.as_bytes());
        bytes[DIGEST_BYTES..].copy_from_slice(self.key_hash.as_bytes());
        bytes
    }
}

/// An entry a proof covers, with the scheme of its key, which picks the leaf circuit that
/// verifies it (design §8.1). The scheme is not part of the entry's bytes: a leaf fixes the
/// tag of its scheme in the key hash it computes, so an entry under the wrong scheme falls in
/// another leaf and another tree, whose root no proof of the entry has. A node derives the
/// scheme from the key it holds, never from a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaggedAuthorizationEntry {
    pub entry: AuthorizationEntry,
    pub scheme: SignatureScheme,
}

/// H([`AUTHORIZATION_LIST_TAG`], `tx_hash_1 || key_hash_1 || … || tx_hash_n || key_hash_n`), over
/// `entries` in order: the output of a proof's leaf over them (design §8.1). Every entry is
/// [`AUTHORIZATION_ENTRY_BYTES`] long, so the concatenation fixes the list.
pub fn authorization_list_hash(entries: &[AuthorizationEntry]) -> Digest {
    let preimage: Vec<u8> = entries
        .iter()
        .flat_map(AuthorizationEntry::to_bytes)
        .collect();
    LedgerHasher::hash(AUTHORIZATION_LIST_TAG, &preimage)
}

#[cfg(test)]
#[path = "authorization_proof_test.rs"]
mod authorization_proof_test;
